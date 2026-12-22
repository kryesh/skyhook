//! Shared Chat wire shapes, independent of compatible server brands.
//! Deserialization is deliberately forgiving: compatible servers add vendor
//! fields, vary placeholder types, and encode values loosely. Fields that carry
//! output are decoded when their intent is unambiguous; everything else is ignored.
use super::ReasoningFormat;
use crate::provider::codec::{
    common::{is_signed, lenient_u64, take_string},
    usage::Observed,
};
use serde_json::{Map, Value};

pub(super) struct Chunk {
    pub choice: Option<Choice>,
    pub usage: Option<Observed>,
}

pub(super) struct Choice {
    pub delta: Delta,
    pub finish_reason: Option<String>,
    // Non-streaming Chat output, sent by some servers in place of deltas.
    pub message: Option<Delta>,
}

impl Choice {
    pub(super) fn read(value: &mut Value) -> Self {
        Self {
            delta: value
                .get_mut("delta")
                .and_then(Delta::read)
                .unwrap_or_default(),
            finish_reason: take_string(value, "finish_reason"),
            message: value.get_mut("message").and_then(Delta::read),
        }
    }
}

#[derive(Default)]
pub(super) struct Delta {
    pub content: Option<String>,
    pub refusal: Option<String>,
    pub reasoning_content: Option<String>,
    pub reasoning: Option<String>,
    /// Signed thinking blocks sent by some proxies, each carrying a fragment of
    /// its `thinking` text and, in a trailing delta, its `signature`.
    pub thinking_blocks: Vec<Native<ThinkingBlock>>,
    /// A router's reasoning objects, each continued across deltas while it receives output.
    pub reasoning_details: Vec<Native<Detail>>,
    pub tool_calls: Option<Vec<ToolDelta>>,
}

impl Delta {
    fn read(value: &mut Value) -> Option<Self> {
        let Value::Object(fields) = value.take() else {
            return None;
        };
        let mut delta = Self::default();
        for (field, value) in fields {
            match field.as_str() {
                "content" => delta.content = lenient_text(value),
                "refusal" => delta.refusal = lenient_text(value),
                "reasoning_content" => delta.reasoning_content = lenient_text(value),
                "reasoning" => delta.reasoning = lenient_text(value),
                "thinking_blocks" => delta.thinking_blocks = lenient_objects(value),
                "reasoning_details" => delta.reasoning_details = lenient_objects(value),
                "tool_calls" => {
                    if let Value::Array(calls) = value {
                        delta.tool_calls =
                            Some(calls.into_iter().filter_map(ToolDelta::read).collect());
                    }
                }
                _ => {}
            }
        }
        Some(delta)
    }

    /// `reasoning_content` is primary; `reasoning` and the thinking blocks'
    /// fragments are fallbacks for the same text. A completing block re-sends
    /// text already carried, so it adds none.
    pub(super) fn take_reasoning_text(&mut self) -> Option<String> {
        self.reasoning_content
            .take()
            .filter(|text| !text.is_empty())
            .or_else(|| self.reasoning.take().filter(|text| !text.is_empty()))
            .or_else(|| {
                let text: String = self.fragments().collect();
                (!text.is_empty()).then_some(text)
            })
    }

    fn fragments(&self) -> impl Iterator<Item = &str> {
        self.thinking_blocks
            .iter()
            .filter(|block| !block.view.completes())
            .filter_map(|block| block.view.text())
    }

    /// Whether the native reasoning field `format` replays carries anything:
    /// thinking text or a block completion, or a detail entry of any kind.
    fn has_native_reasoning(&self, format: ReasoningFormat) -> bool {
        match format {
            ReasoningFormat::ThinkingBlocks => self.thinking_blocks.iter().any(|block| {
                block.view.completes() || block.view.text().is_some_and(|text| !text.is_empty())
            }),
            ReasoningFormat::Details => !self.reasoning_details.is_empty(),
            ReasoningFormat::Text => false,
        }
    }

    /// Whether this delta carries no output a decoder of `format` reads.
    /// Compatible servers vary between omitted, null, and empty placeholders,
    /// including repeated roles.
    pub(super) fn is_noop(&self, format: ReasoningFormat) -> bool {
        [&self.content, &self.refusal]
            .into_iter()
            .chain([&self.reasoning_content, &self.reasoning])
            .all(|text| text.as_ref().is_none_or(String::is_empty))
            && self.fragments().all(str::is_empty)
            && !self.has_native_reasoning(format)
            && self.tool_calls.as_ref().is_none_or(Vec::is_empty)
    }
}

/// A native reasoning object: its typed view, and the object itself for replay.
pub(super) struct Native<T> {
    pub view: T,
    pub raw: Map<String, Value>,
}

/// A `thinking_blocks` entry.
pub(super) enum ThinkingBlock {
    /// Thinking text, sent in fragments. A trailing entry carries the
    /// signature, and with it the block's text so far or an empty marker.
    Thinking {
        text: Option<String>,
        signature: Option<String>,
    },
    /// Opaque redacted thinking, whole on arrival.
    Redacted { data: String },
    /// An entry of another type, or redacted thinking without its data;
    /// ignored.
    Other,
}

impl ParseNative for ThinkingBlock {
    fn parse(raw: &Map<String, Value>) -> Self {
        let field = |name| raw.get(name).and_then(Value::as_str).map(str::to_owned);
        match (raw.get("type").and_then(Value::as_str), field("data")) {
            (Some("redacted_thinking"), Some(data)) => Self::Redacted { data },
            (Some("thinking") | None, _) => Self::Thinking {
                text: field("thinking"),
                signature: field("signature"),
            },
            _ => Self::Other,
        }
    }
}

impl ThinkingBlock {
    pub(super) fn text(&self) -> Option<&str> {
        match self {
            Self::Thinking { text, .. } => text.as_deref(),
            Self::Redacted { .. } | Self::Other => None,
        }
    }

    /// Whether this entry ends its block: a signature, even an empty one, or
    /// redacted data. The next fragment opens another block.
    pub(super) fn completes(&self) -> bool {
        matches!(
            self,
            Self::Thinking {
                signature: Some(_),
                ..
            } | Self::Redacted { .. }
        )
    }

    pub(super) fn is_signed(&self) -> bool {
        match self {
            Self::Thinking { signature, .. } => is_signed(signature.as_deref(), None),
            Self::Redacted { data } => is_signed(None, Some(data)),
            Self::Other => false,
        }
    }
}

/// What a `reasoning_details` entry holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DetailKind {
    /// `reasoning.text`, and entries of unknown type.
    Text,
    Summary,
    Encrypted,
}

impl DetailKind {
    /// The field carrying the entry's readable text; opaque entries have none.
    pub(super) fn text_field(self) -> Option<&'static str> {
        match self {
            Self::Text => Some("text"),
            Self::Summary => Some("summary"),
            Self::Encrypted => None,
        }
    }
}

/// A `reasoning_details` entry, a fragment of the detail at `index`.
pub(super) struct Detail {
    pub kind: DetailKind,
    pub index: Option<u64>,
    pub id: Option<String>,
    pub text: Option<String>,
    pub signed: bool,
}

impl Detail {
    /// Whether this fragment continues the open detail at `index` of `kind` and `id`.
    /// Routers reuse an index across a sequence, so a new type or a different id
    /// starts the next detail; a fragment without an index or id continues one of
    /// its type. Only readable text arrives in fragments: an opaque entry is whole.
    pub(super) fn continues(&self, index: Option<u64>, kind: DetailKind, id: Option<&str>) -> bool {
        self.kind == kind
            && kind.text_field().is_some()
            && (self.index.is_none() || self.index == index)
            && match (self.id.as_deref(), id) {
                (Some(own), Some(open)) => own == open,
                _ => true,
            }
    }
}

impl ParseNative for Detail {
    fn parse(raw: &Map<String, Value>) -> Self {
        let field = |name| raw.get(name).and_then(Value::as_str);
        let kind = match field("type") {
            Some("reasoning.summary") => DetailKind::Summary,
            Some("reasoning.encrypted") => DetailKind::Encrypted,
            _ => DetailKind::Text,
        };
        Self {
            kind,
            index: raw.get("index").and_then(lenient_u64),
            id: field("id").map(str::to_owned),
            text: kind.text_field().and_then(field).map(str::to_owned),
            signed: is_signed(field("signature"), field("data")),
        }
    }
}

pub(super) struct ToolDelta {
    pub index: Option<u64>,
    pub id: Option<String>,
    pub function: Function,
}

#[derive(Default)]
pub(super) struct Function {
    pub name: Option<String>,
    /// Normally a JSON text fragment; some servers send the decoded value.
    pub arguments: Option<String>,
}

impl ToolDelta {
    fn read(mut call: Value) -> Option<Self> {
        if !call.is_object() {
            return None;
        }
        let function = call
            .get_mut("function")
            .map(|function| Function {
                name: take_string(function, "name"),
                // Other JSON values stay as text so argument validation rejects them.
                arguments: match function.get_mut("arguments").map(Value::take) {
                    Some(Value::String(text)) => Some(text),
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.to_string()),
                },
            })
            .unwrap_or_default();
        Some(Self {
            index: call.get("index").and_then(lenient_u64),
            id: take_string(&mut call, "id"),
            function,
        })
    }
}

/// Text, or an array of content parts whose `text` fields are concatenated.
fn lenient_text(value: Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text),
        Value::Array(parts) => Some(
            parts
                .into_iter()
                .filter_map(|mut part| match part {
                    Value::String(text) => Some(text),
                    _ => take_string(&mut part, "text"),
                })
                .collect(),
        ),
        _ => None,
    }
}

/// Native reasoning objects typed by `parse`; other entries are ignored.
fn lenient_objects<T: ParseNative>(value: Value) -> Vec<Native<T>> {
    match value {
        Value::Array(blocks) => blocks
            .into_iter()
            .filter_map(|block| match block {
                Value::Object(raw) => Some(Native {
                    view: T::parse(&raw),
                    raw,
                }),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// A typed view of a native reasoning object.
trait ParseNative {
    fn parse(raw: &Map<String, Value>) -> Self;
}
