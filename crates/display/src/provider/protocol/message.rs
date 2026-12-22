use std::{
    borrow::Cow,
    sync::{Arc, OnceLock},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::provider::protocol::BlockRef;
use skyhook_base::{
    enums::{Kinds, NamedEnum},
    newtype::{Blank, nonblank},
    string_newtype,
};
use skyhook_media::{AttachmentRef, ImageRef};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "role", content = "content", rename_all = "snake_case")]
pub enum Message {
    User(Vec<UserContent>),
    Assistant(Vec<AssistantItem>),
    Tool(Vec<ToolResult>),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UserContent {
    Text {
        text: String,
    },
    Attachment {
        attachment: AttachmentRef,
    },
    /// Text the harness delivered in the conversation rather than the user wrote, such
    /// as job events.
    Runtime {
        text: String,
    },
}

impl UserContent {
    /// Content the harness produced rather than the user or a parent.
    pub fn is_runtime(&self) -> bool {
        matches!(self, Self::Runtime { .. })
    }

    /// The text the model reads, or the attachment whose content is loaded separately.
    pub fn text(&self) -> Result<Cow<'_, str>, &AttachmentRef> {
        match self {
            Self::Text { text } | Self::Runtime { text } => Ok(Cow::Borrowed(text)),
            Self::Attachment { attachment } => Err(attachment),
        }
    }
}

string_newtype! {
    /// Nonblank provider item identity, unique within one response.
    #[derive(PartialOrd, Ord)]
    pub struct ItemId(Blank) = |id| nonblank("identity", id);
}

string_newtype! {
    /// Nonblank block identity, scoped to its item.
    #[derive(PartialOrd, Ord)]
    pub struct BlockId(Blank) = |id| nonblank("identity", id);
}

/// Provider ordering key.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Position(u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("position does not fit the journal")]
pub struct PositionOverflow;

impl Position {
    pub fn get(self) -> u32 {
        self.0
    }
}

impl From<u32> for Position {
    fn from(position: u32) -> Self {
        Self(position)
    }
}

impl TryFrom<usize> for Position {
    type Error = PositionOverflow;
    fn try_from(position: usize) -> Result<Self, PositionOverflow> {
        u32::try_from(position)
            .map(Self)
            .map_err(|_| PositionOverflow)
    }
}

/// A provider-native item. Its blocks and replay state must remain grouped.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Kinds)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[kinds(name = ItemKind)]
pub enum AssistantItem {
    Text {
        id: ItemId,
        position: Position,
        blocks: Vec<TextBlock>,
    },
    Reasoning {
        id: ItemId,
        position: Position,
        blocks: Vec<TextBlock>,
        replay: Option<Replay>,
    },
    ToolCall {
        id: ItemId,
        position: Position,
        call: ToolCall,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct TextBlock {
    pub id: BlockId,
    pub position: Position,
    pub text: String,
}

impl TextBlock {
    /// The identity carried by deltas for this block, independent of arrival order.
    pub fn reference(&self, item: &ItemId) -> BlockRef {
        BlockRef {
            item: item.clone(),
            block: self.id.clone(),
        }
    }
}

/// The visible reply an assistant response projects: its text blocks concatenated,
/// with a whitespace-only projection normalized to none.
///
/// Whitespace-only text is history, since it may separate the calls beside it,
/// but it is not an answer: reasoning models routinely emit a `"\n\n"` text block
/// beside their tool calls. Ask here whether a response said anything, not with
/// `is_empty` on a raw concatenation.
#[must_use]
pub fn visible_text(items: &[AssistantItem]) -> String {
    let text: String = items
        .iter()
        .filter_map(AssistantItem::text_content)
        .collect();
    if text.trim().is_empty() {
        String::new()
    } else {
        text
    }
}

/// Opaque native replay state, attached exactly once to its owning item.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Replay {
    pub provenance: Provenance,
    pub payload: Value,
    pub binding: Binding,
}

/// Where a replay came from. Encoders compare it for equality and never interpret it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Provenance {
    pub format: ReplayFormat,
    pub model: String,
    pub scope: Scope,
}

/// The native shape of a replay payload, which selects the encoder field it returns in.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum ReplayFormat {
    /// Chat Completions reasoning text.
    ChatText,
    /// One entry of a Chat `thinking_blocks` list.
    ChatThinkingBlock,
    /// One entry of a Chat `reasoning_details` sequence.
    ChatReasoningDetail,
    /// A Responses output item.
    Responses,
    /// A Messages content block.
    Messages,
}

string_newtype! {
    /// The configured provider identity a replay is valid under, assigned by the provider
    /// that issued it. Sealed state never crosses to another endpoint or provider name;
    /// readable reasoning does.
    pub struct Scope(Blank) = |scope| nonblank("replay scope", scope);
}

/// How tightly a replay is bound to the history that produced it.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum Binding {
    /// Replays under any history with matching provenance.
    Free,
    /// Signed against the exact preceding conversation; compaction or a mode switch
    /// invalidates it.
    Conversation,
}

impl AssistantItem {
    /// Single-block items with known-good identities, for fixtures and hosts.
    /// Decoders parse wire identities at their boundary instead.
    pub fn text(
        id: impl Into<String>,
        position: impl Into<Position>,
        text: impl Into<String>,
    ) -> Self {
        let BlockRef { item: id, block } = BlockRef::single(id.into());
        Self::Text {
            id,
            position: position.into(),
            blocks: vec![TextBlock {
                id: block,
                position: Position(0),
                text: text.into(),
            }],
        }
    }

    pub fn reasoning(
        id: impl Into<String>,
        position: impl Into<Position>,
        text: impl Into<String>,
        replay: Option<Replay>,
    ) -> Self {
        let BlockRef { item: id, block } = BlockRef::single(id.into());
        Self::Reasoning {
            id,
            position: position.into(),
            blocks: vec![TextBlock {
                id: block,
                position: Position(0),
                text: text.into(),
            }],
            replay,
        }
    }

    pub fn tool_call(id: impl Into<String>, position: impl Into<Position>, call: ToolCall) -> Self {
        Self::ToolCall {
            id: ItemId::try_from(id.into()).expect("item ids are nonblank"),
            position: position.into(),
            call,
        }
    }

    pub fn id(&self) -> &ItemId {
        match self {
            Self::Text { id, .. } | Self::Reasoning { id, .. } | Self::ToolCall { id, .. } => id,
        }
    }

    pub fn position(&self) -> Position {
        match self {
            Self::Text { position, .. }
            | Self::Reasoning { position, .. }
            | Self::ToolCall { position, .. } => *position,
        }
    }

    pub fn replay(&self) -> Option<&Replay> {
        match self {
            Self::Reasoning { replay, .. } => replay.as_ref(),
            Self::Text { .. } | Self::ToolCall { .. } => None,
        }
    }

    pub fn call(&self) -> Option<&ToolCall> {
        match self {
            Self::ToolCall { call, .. } => Some(call),
            Self::Text { .. } | Self::Reasoning { .. } => None,
        }
    }

    /// Concatenates a text item's blocks; other kinds project no text.
    pub fn text_content(&self) -> Option<String> {
        match self {
            Self::Text { blocks, .. } => {
                Some(blocks.iter().map(|block| block.text.as_str()).collect())
            }
            Self::Reasoning { .. } | Self::ToolCall { .. } => None,
        }
    }

    /// Whether the item carries nothing a turn can stand on: text that says
    /// nothing, or reasoning, which accompanies an action but is never one.
    pub fn is_content_free(&self) -> bool {
        match self {
            Self::Text { blocks, .. } => blocks.iter().all(|block| block.text.trim().is_empty()),
            Self::Reasoning { .. } => true,
            Self::ToolCall { .. } => false,
        }
    }

    /// Drop replay bound to the conversation that produced it, keeping readable text.
    pub fn unbind(&mut self) {
        if let Self::Reasoning { replay, .. } = self
            && replay
                .as_ref()
                .is_some_and(|replay| replay.binding == Binding::Conversation)
        {
            *replay = None;
        }
    }
}

/// Immutable JSON shared by a call or its result and later requests. The wire
/// representation is always the value, including on non-JSON transports. HTTP
/// protocols that send JSON *text* can use the exact same spelling repeatedly.
#[derive(Clone, Deserialize)]
#[serde(from = "Value")]
pub struct ToolJson(Arc<Json>);

enum Json {
    Value(Value, OnceLock<Box<str>>),
    Text(Box<str>, OnceLock<Value>),
}

impl From<Value> for ToolJson {
    fn from(value: Value) -> Self {
        Self(Arc::new(Json::Value(value, OnceLock::new())))
    }
}

impl ToolJson {
    /// Compact JSON, preserving key order. Serialization of this wrapper still
    /// emits the typed value, not a JSON string.
    pub fn json(&self) -> &str {
        match &*self.0 {
            Json::Value(value, text) => text.get_or_init(|| value.to_string().into_boxed_str()),
            Json::Text(text, _) => text,
        }
    }

    /// Once a text protocol has sent this JSON and no other consumer needs the
    /// tree, keep just its text. A switch to a typed protocol can then recover
    /// the tree once. Only release values the JSON reader can reproduce.
    pub fn release_tree(&mut self) {
        fn recoverable(value: &Value, budget: usize) -> bool {
            match value {
                Value::Array(items) => {
                    budget > 0 && items.iter().all(|item| recoverable(item, budget - 1))
                }
                Value::Object(items) => {
                    // With raw_value or arbitrary_precision, serde_json treats a
                    // reserved first key as a special value rather than a map.
                    let first = items.keys().next();
                    budget > 0
                        && !first.is_some_and(|key| key.starts_with("$serde_json::"))
                        && items.values().all(|item| recoverable(item, budget - 1))
                }
                _ => true,
            }
        }
        // serde_json starts at 128 and rejects the 128th open container.
        if let Some(inner) = Arc::get_mut(&mut self.0)
            && let Json::Value(value, text) = inner
            && text.get().is_some()
            && recoverable(value, 127)
        {
            *inner = Json::Text(text.take().unwrap(), OnceLock::new());
        }
    }
}

impl std::ops::Deref for ToolJson {
    type Target = Value;
    fn deref(&self) -> &Value {
        match &*self.0 {
            Json::Value(value, _) => value,
            Json::Text(text, value) => {
                value.get_or_init(|| serde_json::from_str(text).expect("bounded serialized JSON"))
            }
        }
    }
}

impl AsRef<Value> for ToolJson {
    fn as_ref(&self) -> &Value {
        self
    }
}

impl std::fmt::Debug for ToolJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_ref().fmt(f)
    }
}

impl std::fmt::Display for ToolJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_ref().fmt(f)
    }
}

impl PartialEq for ToolJson {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || **self == **other
    }
}

impl Eq for ToolJson {}

impl Serialize for ToolJson {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_ref().serialize(serializer)
    }
}

/// A completed call: identity is nonblank and arguments are a JSON object.
/// Fields are private (also through serde); provider name rules stay at their boundaries.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(try_from = "RawToolCall")]
pub struct ToolCall {
    id: String,
    name: String,
    arguments: ToolJson,
}

/// Wire/journal DTO; its shape intentionally matches the original completed call.
#[derive(Deserialize)]
struct RawToolCall {
    id: String,
    name: String,
    arguments: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ToolCallError {
    #[error("tool call ID must be nonblank")]
    EmptyId,
    #[error("tool call name must be nonblank")]
    EmptyName,
    #[error("tool call arguments must be a JSON object")]
    ArgumentsNotObject,
}

impl ToolCall {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: Value,
    ) -> Result<Self, ToolCallError> {
        let id = id.into();
        let name = name.into();
        if id.trim().is_empty() {
            return Err(ToolCallError::EmptyId);
        }
        if name.trim().is_empty() {
            return Err(ToolCallError::EmptyName);
        }
        if !arguments.is_object() {
            return Err(ToolCallError::ArgumentsNotObject);
        }
        Ok(Self {
            id,
            name,
            arguments: arguments.into(),
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn arguments(&self) -> &Map<String, Value> {
        self.arguments.as_object().expect("validated object")
    }

    /// The same object as `arguments`, as compact JSON in its original key order.
    pub fn arguments_json(&self) -> &str {
        self.arguments.json()
    }

    /// Release a typed argument tree no longer in use; see [`ToolJson::release_tree`].
    pub fn release_arguments(&mut self) {
        self.arguments.release_tree();
    }

    pub fn into_parts(mut self) -> (String, String, Map<String, Value>) {
        let arguments = match Arc::get_mut(&mut self.arguments.0) {
            Some(Json::Value(Value::Object(value), _)) => std::mem::take(value),
            _ => self.arguments().clone(),
        };
        (self.id, self.name, arguments)
    }
}

impl TryFrom<RawToolCall> for ToolCall {
    type Error = ToolCallError;

    fn try_from(raw: RawToolCall) -> Result<Self, Self::Error> {
        Self::new(raw.id, raw.name, raw.arguments)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct ToolResult {
    pub call_id: String,
    pub name: String,
    /// The JSON the model receives, shared by the committed message and later requests.
    pub result: ToolJson,
    #[serde(default)]
    pub images: Vec<ImageRef>,
    #[serde(default)]
    pub is_error: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_json_text_preserves_the_typed_wire_value() {
        let nested = (0..160).fold(Value::Null, |v, _| Value::Array(vec![v]));
        let raw = "$serde_json::private::RawValue";
        for object in [
            json!({"z": -0.0, raw: "not JSON", "a": [1e300, null, "☄\n\""]}),
            json!({"deep": nested}),
            json!({raw: "1"}),
            json!({"nested": [{raw: "not JSON"}]}),
            json!({"$serde_json::private::Number": "1"}),
        ] {
            let mut call = ToolCall::new("c", "read", object.clone()).unwrap();
            let mut result = ToolJson::from(object.clone());
            let wire = object.to_string();
            assert_eq!(call.arguments_json(), wire);
            assert_eq!(result.json(), wire);
            call.release_arguments();
            result.release_tree();
            assert_eq!(call.arguments(), object.as_object().unwrap());
            assert_eq!(*result, object);
            assert_eq!(serde_json::to_string(&result).unwrap(), wire);
            assert_eq!(Value::Object(call.into_parts().2).to_string(), wire);
            assert_eq!(
                rmp_serde::to_vec_named(&result).unwrap(),
                rmp_serde::to_vec_named(&object).unwrap()
            );
            assert_eq!(format!("{result:#}"), format!("{object:#}"));
        }
    }

    fn tool_call() -> AssistantItem {
        AssistantItem::tool_call(
            "call",
            1,
            ToolCall::new("call", "tool", serde_json::json!({})).unwrap(),
        )
    }

    /// The shape a reasoning model emits on a working turn: private reasoning, a
    /// blank text block, and the calls. That turn answered nothing, so it must
    /// project no visible text and stay distinct from a real reply.
    #[test]
    fn visible_text_is_verbatim_and_blank_text_projects_nothing() {
        for blank in ["", "\n\n", " ", "\t\n ", "\r\n"] {
            let items = vec![
                AssistantItem::reasoning("thought", 0, "private", None),
                AssistantItem::text("blank", 1, blank),
                tool_call(),
            ];
            assert_eq!(visible_text(&items), "", "blank text {blank:?}");
            // The call makes the turn; blank text and reasoning alone would not.
            assert!(!crate::session::Message::Assistant(items).is_content_free());
        }
        // Real text is projected byte for byte, including surrounding whitespace and
        // block boundaries, so a child reply keeps matching the committed assistant text.
        let block = |id: &str, position, text: &str| TextBlock {
            id: BlockId::try_from(id.to_owned()).unwrap(),
            position: Position(position),
            text: text.into(),
        };
        let items = vec![
            AssistantItem::reasoning("thought", 0, "private", None),
            AssistantItem::Text {
                id: ItemId::try_from("answer".to_owned()).unwrap(),
                position: Position(1),
                blocks: vec![block("a", 0, " first"), block("b", 1, "\nsecond ")],
            },
            tool_call(),
            AssistantItem::text("more", 3, "third"),
        ];
        assert_eq!(visible_text(&items), " first\nsecond third");
        assert_eq!(items[1].text_content().as_deref(), Some(" first\nsecond "));
        assert_eq!(items[0].text_content(), None);
    }

    use serde_json::json;

    #[test]
    fn identities_and_positions_are_parsed_at_the_boundary() {
        assert_eq!(ItemId::try_from(" ".to_owned()), Err(Blank("identity")));
        assert_eq!(BlockId::try_from(String::new()), Err(Blank("identity")));
        assert_eq!(Position::try_from(usize::MAX), Err(PositionOverflow));
        let item: AssistantItem =
            serde_json::from_value(json!({"kind":"text", "id":"t", "position":3,
                "blocks":[{"id":"t:0", "position":0, "text":"hi"}]}))
            .unwrap();
        assert_eq!(item, AssistantItem::text("t", 3, "hi"));
        assert!(
            serde_json::from_value::<AssistantItem>(json!({"kind":"text", "id":"",
            "position":0, "blocks":[]}))
            .is_err()
        );
    }
}
