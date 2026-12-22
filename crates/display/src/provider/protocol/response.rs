use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::provider::{ProviderError, ProviderErrorKind};

use super::{AssistantItem, BlockId, ItemId, ItemKind, Position, ToolCall};

/// One provider stream item. Deltas are display only; `End` carries the whole
/// response and supersedes every delta before it.
#[derive(Clone, Debug, PartialEq)]
pub enum ResponseEvent {
    /// Provisional text for one block. The first delta for a block opens it; arrival
    /// order is display order. Tool-call deltas carry argument JSON fragments.
    Delta {
        block: BlockRef,
        kind: ItemKind,
        text: String,
    },
    /// A cumulative snapshot, not an increment.
    Usage(Usage),
    /// The authoritative response. Nothing follows it.
    End(Completion),
}

impl ResponseEvent {
    /// The event, with a usage snapshot checked by [`Usage::check`].
    pub fn checked(self) -> Result<Self, UsageError> {
        match self {
            Self::Usage(usage) => usage.check().map(Self::Usage),
            event => Ok(event),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlockRef {
    pub item: ItemId,
    pub block: BlockId,
}

impl BlockRef {
    /// The one block of a single-block item, as its constructors and the
    /// index-addressed decoders key it.
    pub fn single(item: impl std::fmt::Display) -> Self {
        Self {
            block: BlockId::try_from(format!("{item}:0")).expect("suffixed id is nonblank"),
            item: ItemId::try_from(item.to_string()).expect("item ids are nonblank"),
        }
    }
}

/// A complete response: its items, and each item's blocks, in position order, and how it
/// ended. Built only through the constructors, which decide what a tool call may follow.
#[derive(Clone, Debug, PartialEq)]
pub struct Completion {
    items: Vec<AssistantItem>,
    outcome: Outcome,
}

/// How a response ended, as the journal records it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Answer,
    ToolUse,
    Cut(CutReason),
}

/// Why a response ended before a normal finish. Retained text and reasoning stay in
/// the completion; tool calls never do.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CutReason {
    MaxTokens,
    Refusal,
    /// The provider ended without a normal finish it could name.
    Incomplete,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CompletionError {
    #[error("tool use without any tool call")]
    NoCalls,
    #[error("tool calls on a response that does not authorize them")]
    UnauthorizedCalls,
    #[error("duplicate item id {0}")]
    DuplicateItem(ItemId),
    #[error("duplicate item position {0}")]
    DuplicatePosition(u32),
    #[error("duplicate block position {1} in item {0}")]
    DuplicateBlockPosition(ItemId, u32),
    #[error("duplicate tool call id {0}")]
    DuplicateCall(String),
    #[error("text item {0} has no blocks")]
    BlocklessText(ItemId),
}

impl From<CompletionError> for ProviderError {
    fn from(error: CompletionError) -> Self {
        ProviderErrorKind::Protocol.error(error.to_string())
    }
}

/// Positions are journal keys, scoped to a response for items and to an item for blocks.
fn order<T>(entries: &mut [T], position: impl Fn(&T) -> Position) -> Result<(), u32> {
    entries.sort_unstable_by_key(&position);
    for [a, b] in entries.array_windows() {
        if position(a) == position(b) {
            return Err(position(a).get());
        }
    }
    Ok(())
}

impl Completion {
    /// A normal finish without tool calls.
    pub fn answer(items: Vec<AssistantItem>) -> Result<Self, CompletionError> {
        Self::validated(items, Some(Outcome::Answer))
    }

    /// A normal finish whose tool calls the runtime may execute.
    pub fn tool_use(items: Vec<AssistantItem>) -> Result<Self, CompletionError> {
        Self::validated(items, Some(Outcome::ToolUse))
    }

    /// An abnormal end keeping whatever safe content the decoder retained.
    pub fn cut(items: Vec<AssistantItem>, reason: CutReason) -> Result<Self, CompletionError> {
        Self::validated(items, Some(Outcome::Cut(reason)))
    }

    /// A normal finish with calls when there are any, otherwise an answer.
    pub fn finished(items: Vec<AssistantItem>) -> Result<Self, CompletionError> {
        Self::validated(items, None)
    }

    fn validated(
        mut items: Vec<AssistantItem>,
        expected: Option<Outcome>,
    ) -> Result<Self, CompletionError> {
        order(&mut items, AssistantItem::position).map_err(CompletionError::DuplicatePosition)?;
        let mut ids = BTreeSet::new();
        let mut calls = BTreeSet::new();
        for item in &mut items {
            match item {
                AssistantItem::Text { id, blocks, .. } if blocks.is_empty() => {
                    return Err(CompletionError::BlocklessText(id.clone()));
                }
                AssistantItem::Text { id, blocks, .. }
                | AssistantItem::Reasoning { id, blocks, .. } => {
                    order(blocks, |block| block.position)
                        .map_err(|at| CompletionError::DuplicateBlockPosition(id.clone(), at))?;
                }
                AssistantItem::ToolCall { .. } => {}
            }
            if !ids.insert(item.id()) {
                return Err(CompletionError::DuplicateItem(item.id().clone()));
            }
            if let Some(call) = item.call()
                && !calls.insert(call.id())
            {
                return Err(CompletionError::DuplicateCall(call.id().to_owned()));
            }
        }
        let outcome = match (expected, calls.is_empty()) {
            (Some(Outcome::ToolUse), true) => return Err(CompletionError::NoCalls),
            (Some(Outcome::Answer | Outcome::Cut(_)), false) => {
                return Err(CompletionError::UnauthorizedCalls);
            }
            (Some(outcome), _) => outcome,
            (None, true) => Outcome::Answer,
            (None, false) => Outcome::ToolUse,
        };
        Ok(Self { items, outcome })
    }

    pub fn outcome(&self) -> Outcome {
        self.outcome
    }

    pub fn items(&self) -> &[AssistantItem] {
        &self.items
    }

    #[must_use]
    pub fn into_items(self) -> Vec<AssistantItem> {
        self.items
    }

    /// Nonempty exactly when the outcome is `ToolUse`.
    pub fn calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.items.iter().filter_map(AssistantItem::call)
    }

    /// The readable blocks in position order, reusing streamed text where the
    /// completion confirms it. The first delta sets the start even for replaced text.
    fn blocks(&self, streamed: &mut [LiveBlock], now: i64) -> Vec<LiveBlock> {
        let mut result = Vec::new();
        for item in &self.items {
            let (blocks, kind) = match item {
                AssistantItem::Text { blocks, .. } => (blocks, ItemKind::Text),
                AssistantItem::Reasoning { blocks, .. } => (blocks, ItemKind::Reasoning),
                AssistantItem::ToolCall { .. } => continue,
            };
            for text in blocks {
                let block = text.reference(item.id());
                let live = streamed.iter_mut().find(|live| live.block == block);
                let (began, text) = match live {
                    Some(live) if live.text == text.text => {
                        (live.began, std::mem::take(&mut live.text))
                    }
                    Some(live) => (live.began, text.text.clone()),
                    None => (now, text.text.clone()),
                };
                result.push(LiveBlock {
                    block,
                    kind,
                    text,
                    began,
                });
            }
        }
        result
    }
}

/// A response's cumulative token counts as its provider reported them; a count the
/// provider did not report is absent, not zero.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Usage {
    /// Non-cached input tokens (including cache creation).
    pub input_tokens: Option<u64>,
    /// Cache-read input tokens, excluded from `input_tokens`.
    pub cached_input_tokens: Option<u64>,
    /// The part of `input_tokens` written to the provider's cache.
    pub cache_write_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

/// Token counts summed over usage reports, each missing count adding nothing.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct UsageTotals {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
}

impl UsageTotals {
    /// Every input token, read from a cache or not.
    pub fn all_input(&self) -> u64 {
        self.input_tokens.saturating_add(self.cached_input_tokens)
    }

    pub fn add(&mut self, usage: Usage) {
        let add = |total: &mut u64, count: Option<u64>| {
            *total = total.saturating_add(count.unwrap_or_default());
        };
        add(&mut self.input_tokens, usage.input_tokens);
        add(&mut self.cached_input_tokens, usage.cached_input_tokens);
        add(
            &mut self.cache_write_input_tokens,
            usage.cache_write_input_tokens,
        );
        add(&mut self.output_tokens, usage.output_tokens);
    }

    pub fn merge(&mut self, totals: Self) {
        self.input_tokens = self.input_tokens.saturating_add(totals.input_tokens);
        self.cached_input_tokens =
            (self.cached_input_tokens).saturating_add(totals.cached_input_tokens);
        self.cache_write_input_tokens =
            (self.cache_write_input_tokens).saturating_add(totals.cache_write_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(totals.output_tokens);
    }
}

/// A usage report claiming more cache writes than the input they are part of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("usage reports {cache_writes} cache-write tokens, more than its {input} input tokens")]
pub struct UsageError {
    pub cache_writes: u64,
    pub input: u64,
}

impl From<UsageError> for ProviderError {
    fn from(error: UsageError) -> Self {
        ProviderErrorKind::Protocol.error(error.to_string())
    }
}

impl Usage {
    /// A report of every count.
    #[must_use]
    pub const fn prompted(input: u64, cached: u64, written: u64, output: u64) -> Self {
        Self {
            input_tokens: Some(input),
            cached_input_tokens: Some(cached),
            cache_write_input_tokens: Some(written),
            output_tokens: Some(output),
        }
    }

    /// The whole prompt, cached or not. Unknown without the input count; missing cache
    /// reads add nothing.
    pub fn prompt_tokens(self) -> Option<u64> {
        let cached = self.cached_input_tokens.unwrap_or_default();
        Some(self.input_tokens?.saturating_add(cached))
    }

    /// What the request and its response occupy of the context: the whole prompt and
    /// the output, when the prompt is known.
    pub fn occupancy(self) -> Option<u64> {
        let output = self.output_tokens.unwrap_or_default();
        Some(self.prompt_tokens()?.saturating_add(output))
    }

    /// Cache writes are part of input, so a report claiming more is invalid.
    pub fn check(self) -> Result<Self, UsageError> {
        match (self.cache_write_input_tokens, self.input_tokens) {
            (Some(cache_writes), Some(input)) if cache_writes > input => Err(UsageError {
                cache_writes,
                input,
            }),
            _ => Ok(self),
        }
    }

    /// Add `usage`'s counts; a count only one side reported adds as it is.
    pub fn accumulate(&mut self, usage: Self) {
        let add = |count: &mut Option<u64>, other: Option<u64>| {
            *count = match (*count, other) {
                (Some(count), Some(other)) => Some(count.saturating_add(other)),
                (count, other) => count.or(other),
            };
        };
        add(&mut self.input_tokens, usage.input_tokens);
        add(&mut self.cached_input_tokens, usage.cached_input_tokens);
        add(
            &mut self.cache_write_input_tokens,
            usage.cache_write_input_tokens,
        );
        add(&mut self.output_tokens, usage.output_tokens);
    }
}

/// The arrival-ordered provisional view of an in-flight response, as observers see
/// it: a usage report changes nothing in it. Consuming `push` makes "an event after the end"
/// unrepresentable.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "LiveParts")]
pub struct LiveResponse {
    blocks: Vec<LiveBlock>,
    /// The block the latest delta extended.
    current: Option<usize>,
}

#[derive(Deserialize)]
struct LiveParts {
    blocks: Vec<LiveBlock>,
    current: Option<usize>,
}

#[derive(Debug, thiserror::Error)]
#[error("a live response's current block is none of its {0} blocks")]
pub struct NoSuchBlock(usize);

impl TryFrom<LiveParts> for LiveResponse {
    type Error = NoSuchBlock;

    fn try_from(parts: LiveParts) -> Result<Self, NoSuchBlock> {
        let LiveParts { blocks, current } = parts;
        match current {
            Some(index) if index >= blocks.len() => Err(NoSuchBlock(blocks.len())),
            _ => Ok(Self { blocks, current }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LiveBlock {
    pub block: BlockRef,
    pub kind: ItemKind,
    pub text: String,
    /// When its first delta arrived, on the host's clock (epoch milliseconds); for a
    /// block only the end carried, when the response ended.
    pub began: i64,
}

/// How long a reasoning item of a response streamed, on the host's clock (epoch
/// milliseconds): from when its first block began until the block that arrived after
/// its last began, or the response ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningSpan {
    pub item: ItemId,
    pub began: i64,
    pub ended: i64,
}

pub enum Step {
    Open(LiveResponse),
    Ended {
        completion: Completion,
        /// The authoritative text in position order, keyed like the deltas were.
        blocks: Vec<LiveBlock>,
        /// Each reasoning item of the completion that streamed, in position order.
        reasoning: Vec<ReasoningSpan>,
    },
}

impl LiveResponse {
    /// Fold `event`, which arrived at `now` on the host's clock (epoch milliseconds).
    #[must_use]
    pub fn push(mut self, event: ResponseEvent, now: i64) -> Step {
        match event {
            ResponseEvent::Delta { block, kind, text } => {
                let index = self
                    .current
                    .filter(|&index| self.blocks[index].block == block)
                    .or_else(|| self.blocks.iter().position(|live| live.block == block));
                let index = match index {
                    Some(index) => {
                        self.blocks[index].text.push_str(&text);
                        index
                    }
                    None => {
                        self.blocks.push(LiveBlock {
                            block,
                            kind,
                            text,
                            began: now,
                        });
                        self.blocks.len() - 1
                    }
                };
                self.current = Some(index);
                Step::Open(self)
            }
            ResponseEvent::Usage(_) => Step::Open(self),
            ResponseEvent::End(completion) => Step::Ended {
                reasoning: self.reasoning(&completion, now),
                blocks: completion.blocks(&mut self.blocks, now),
                completion,
            },
        }
    }

    /// The span of each reasoning item of `completion`, which ended at `ended`, that
    /// streamed: each block lasts until the next to arrive began, the last until the end.
    /// Reasoning that streamed under an item the end does not keep, as a provider may
    /// replace what it streamed with what it ends with, counts toward the kept reasoning
    /// item that streamed right after it.
    fn reasoning(&self, completion: &Completion, ended: i64) -> Vec<ReasoningSpan> {
        let kept: Vec<&ItemId> = (completion.items().iter())
            .filter(|item| matches!(item, AssistantItem::Reasoning { .. }))
            .map(AssistantItem::id)
            .collect();
        let ends = (self.blocks.iter().skip(1)).map(|next| next.began);
        let mut timed: Vec<(&ItemId, i64, i64)> = Vec::new();
        let mut replaced = None;
        for (live, end) in self.blocks.iter().zip(ends.chain([ended])) {
            // The host's clock may step back: a block then lasts no time, never less.
            let end = end.max(live.began);
            let item = &live.block.item;
            if !kept.contains(&item) {
                replaced = match live.kind {
                    ItemKind::Reasoning => replaced.or(Some(live.began)),
                    ItemKind::Text | ItemKind::ToolCall => None,
                };
                continue;
            }
            let began = replaced
                .take()
                .map_or(live.began, |from: i64| from.min(live.began));
            match timed.iter_mut().find(|(owner, ..)| *owner == item) {
                Some((_, from, to)) => (*from, *to) = ((*from).min(began), (*to).max(end)),
                None => timed.push((item, began, end)),
            }
        }
        let spans = kept.into_iter().filter_map(|item| {
            let &(_, began, ended) = timed.iter().find(|(owner, ..)| *owner == item)?;
            let item = item.clone();
            Some(ReasoningSpan { item, began, ended })
        });
        spans.collect()
    }

    pub fn blocks(&self) -> &[LiveBlock] {
        &self.blocks
    }

    /// The block still being streamed: the one the latest delta extended.
    pub fn current(&self) -> Option<&BlockRef> {
        self.current.map(|index| &self.blocks[index].block)
    }

    /// The index of the block still being streamed.
    pub fn current_index(&self) -> Option<usize> {
        self.current
    }

    /// Fold `growth`, reporting visible changes; none where it was not cut from this copy.
    pub(crate) fn grow(&mut self, growth: crate::updates::Growth) -> Option<Vec<usize>> {
        let current = growth.current;
        let mut changed = growth.extend(&mut self.blocks)?;
        let previous = self.current.replace(current);
        // Only reasoning shows which block is still streaming, even with no new text.
        let reasoning = |&index: &usize| self.blocks[index].kind == ItemKind::Reasoning;
        if previous != self.current {
            changed.extend(previous.filter(reasoning));
            changed.extend(self.current.filter(reasoning));
        }
        Some(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{TextBlock, visible_text};
    use super::*;
    use serde_json::json;
    use std::assert_matches;

    fn call(id: &str) -> ToolCall {
        ToolCall::new(id, "run", json!({})).unwrap()
    }

    fn block(item: &str, block: &str) -> BlockRef {
        BlockRef {
            item: ItemId::try_from(item.to_owned()).unwrap(),
            block: BlockId::try_from(block.to_owned()).unwrap(),
        }
    }

    fn delta(item: &str, block_id: &str, kind: ItemKind, text: &str) -> ResponseEvent {
        ResponseEvent::Delta {
            block: block(item, block_id),
            kind,
            text: text.into(),
        }
    }

    #[test]
    fn constructors_decide_which_calls_may_follow() {
        let text = || AssistantItem::text("t", 0, "answer");
        let tool = || AssistantItem::tool_call("c", 1, call("call"));
        assert_eq!(
            Completion::answer(vec![text(), tool()]).unwrap_err(),
            CompletionError::UnauthorizedCalls
        );
        assert_eq!(
            Completion::cut(vec![tool()], CutReason::MaxTokens).unwrap_err(),
            CompletionError::UnauthorizedCalls
        );
        assert_eq!(
            Completion::tool_use(vec![text()]).unwrap_err(),
            CompletionError::NoCalls
        );
        let finished = Completion::finished(vec![text(), tool()]).unwrap();
        assert_eq!(finished.outcome(), Outcome::ToolUse);
        assert_eq!(finished.calls().count(), 1);
        let answered = Completion::finished(vec![text()]).unwrap();
        assert_eq!(
            (answered.outcome(), answered.calls().count()),
            (Outcome::Answer, 0)
        );
        let cut = Completion::cut(vec![text()], CutReason::Refusal).unwrap();
        assert_eq!(cut.outcome(), Outcome::Cut(CutReason::Refusal));
        assert!(Completion::answer(Vec::new()).unwrap().items().is_empty());
    }

    #[test]
    fn items_are_unique_by_id_position_and_call_and_ordered_by_position() {
        let later = AssistantItem::text("later", 7, "B");
        let earlier = AssistantItem::text("earlier", 2, "A");
        let ordered = Completion::answer(vec![later, earlier]).unwrap();
        let ids: Vec<_> = ordered
            .items()
            .iter()
            .map(|item| item.id().as_str())
            .collect();
        assert_eq!(ids, ["earlier", "later"]);
        // So are an item's blocks.
        let block = |at: u32, text: &str| TextBlock {
            id: BlockId::try_from(format!("t:{text}")).unwrap(),
            position: at.into(),
            text: text.to_owned(),
        };
        let text = |blocks| AssistantItem::Text {
            id: ItemId::try_from("t".to_owned()).unwrap(),
            position: 0.into(),
            blocks,
        };
        let ordered = Completion::answer(vec![text(vec![block(1, "B"), block(0, "A")])]).unwrap();
        assert_eq!(visible_text(ordered.items()), "AB");
        let duplicate = text(vec![block(1, "B"), block(0, "A"), block(1, "C")]);
        assert_matches!(
            Completion::answer(vec![duplicate]),
            Err(CompletionError::DuplicateBlockPosition(_, 1))
        );
        let same_id = vec![
            AssistantItem::text("i", 0, "a"),
            AssistantItem::text("i", 1, "b"),
        ];
        assert_matches!(
            Completion::answer(same_id).unwrap_err(),
            CompletionError::DuplicateItem(_)
        );
        let same_position = vec![
            AssistantItem::text("a", 0, "a"),
            AssistantItem::text("b", 0, "b"),
        ];
        assert_eq!(
            Completion::answer(same_position).unwrap_err(),
            CompletionError::DuplicatePosition(0)
        );
        let same_call = vec![
            AssistantItem::tool_call("first", 0, call("same")),
            AssistantItem::tool_call("second", 1, call("same")),
        ];
        assert_eq!(
            Completion::tool_use(same_call).unwrap_err(),
            CompletionError::DuplicateCall("same".into())
        );
        assert_matches!(
            Completion::answer(vec![text(Vec::new())]).unwrap_err(),
            CompletionError::BlocklessText(_)
        );
        // Reasoning may be replay-only; a blank text block is content.
        let replay_only = AssistantItem::Reasoning {
            id: ItemId::try_from("r".to_owned()).unwrap(),
            position: 0.into(),
            blocks: Vec::new(),
            replay: None,
        };
        let blank = AssistantItem::text("blank", 1, "");
        assert!(Completion::answer(vec![replay_only, blank]).is_ok());
    }

    #[test]
    fn cache_writes_may_equal_input_but_never_exceed_it() {
        let valid = Usage::prompted(100, 0, 100, 0);
        assert_eq!(
            ResponseEvent::Usage(valid).checked(),
            Ok(ResponseEvent::Usage(valid))
        );
        let invalid = Usage::prompted(100, 0, 101, 0);
        let error = ResponseEvent::Usage(invalid).checked().unwrap_err();
        assert_eq!(
            ProviderError::from(error).kind(),
            crate::provider::ProviderErrorKind::Protocol
        );
    }

    #[test]
    fn live_view_keeps_arrival_order_and_tracks_the_current_block() {
        let usage = |input, cached, output| Usage::prompted(input, cached, 0, output);
        let live = LiveResponse::default();
        assert!(live.blocks().is_empty() && live.current().is_none());
        let Step::Open(live) = live.push(ResponseEvent::Usage(usage(100, 50, 3)), 0) else {
            panic!("usage keeps the response open")
        };
        assert!(live.blocks().is_empty());
        let events = [
            delta("later", "b", ItemKind::Text, "B"),
            delta("reason", "s", ItemKind::Reasoning, "think"),
            delta("later", "b", ItemKind::Text, "?"),
            ResponseEvent::Usage(usage(10, 5, 6)),
        ];
        let live = events
            .into_iter()
            .fold(live, |live, event| match live.push(event, 0) {
                Step::Open(live) => live,
                Step::Ended { .. } => panic!("deltas keep the response open"),
            });
        assert_eq!(live.current(), Some(&block("later", "b")));
        let texts: Vec<_> = live
            .blocks()
            .iter()
            .map(|live| (live.kind, live.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            [(ItemKind::Text, "B?"), (ItemKind::Reasoning, "think")]
        );
        let completion = Completion::answer(vec![AssistantItem::text("later", 0, "B?")]).unwrap();
        let Step::Ended {
            completion: ended,
            blocks,
            ..
        } = live.push(ResponseEvent::End(completion.clone()), 0)
        else {
            panic!("end closes the response")
        };
        assert_eq!(ended, completion);
        let final_texts: Vec<_> = blocks.iter().map(|live| live.text.as_str()).collect();
        assert_eq!(final_texts, ["B?"]);
        assert_eq!(blocks[0].block, block("later", "later:0"));
    }

    /// A block begins as its first delta arrives, or as the end carries it. A reasoning
    /// item lasts from its first block's beginning until the block that arrived after
    /// its last began, or the response ended; one that never streamed has no span.
    /// Reasoning the end does not keep counts toward the kept reasoning streamed right
    /// after it, and toward nothing past another kind of block.
    #[test]
    fn a_reasoning_item_lasts_until_the_next_block_begins() {
        let streamed = [
            (5, delta("plain", "plain:0", ItemKind::Reasoning, "p")),
            (10, delta("first", "first:0", ItemKind::Reasoning, "a")),
            (15, delta("second", "second:0", ItemKind::Reasoning, "b")),
            (20, delta("first", "first:0", ItemKind::Reasoning, "a")),
            // The host's clock stepped back.
            (12, delta("dropped", "dropped:0", ItemKind::Reasoning, "q")),
            (14, delta("answer", "answer:0", ItemKind::Text, "c")),
            (30, delta("last", "last:0", ItemKind::Reasoning, "d")),
        ];
        let live = streamed
            .into_iter()
            .fold(LiveResponse::default(), |live, (now, event)| {
                match live.push(event, now) {
                    Step::Open(live) => live,
                    Step::Ended { .. } => panic!("deltas keep the response open"),
                }
            });
        let began: Vec<_> = live.blocks().iter().map(|block| block.began).collect();
        assert_eq!(began, [5, 10, 15, 12, 14, 30]);
        let completion = Completion::answer(vec![
            AssistantItem::reasoning("first", 0, "aa", None),
            AssistantItem::reasoning("second", 1, "b", None),
            AssistantItem::reasoning("unstreamed", 2, "e", None),
            AssistantItem::text("answer", 3, "c"),
            AssistantItem::reasoning("last", 4, "d", None),
        ])
        .unwrap();
        let Step::Ended {
            blocks, reasoning, ..
        } = live.push(ResponseEvent::End(completion), 40)
        else {
            panic!("end closes the response")
        };
        let began: Vec<_> = blocks.iter().map(|block| block.began).collect();
        assert_eq!(began, [10, 15, 40, 14, 30]);
        let span = |item: &str, began, ended| ReasoningSpan {
            item: ItemId::try_from(item.to_owned()).unwrap(),
            began,
            ended,
        };
        // A block the clock stepped back behind lasts no time, never less.
        assert_eq!(
            reasoning,
            [
                span("first", 5, 15),
                span("second", 15, 15),
                span("last", 30, 40)
            ]
        );
    }
}
