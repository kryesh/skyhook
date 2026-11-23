//! Provider-neutral request, response, and conversation protocol.

mod context;
mod message;
mod request;
mod response;

#[cfg(test)]
pub use context::state;
pub use context::{Entry, State, StateLifetime, sent};
pub use message::{
    AssistantItem, Binding, BlockId, ItemId, ItemKind, Message, Position, PositionOverflow,
    Provenance, Replay, ReplayFormat, Scope, TextBlock, ToolCall, ToolCallError, ToolResult,
    UserContent, visible_text,
};
pub use request::{
    ContextId, HistoryLifetime, InvalidResponseSchema, ModelRequest, ResponseSchema, SystemSegment,
    WireModel,
};
pub use response::{
    BlockRef, Completion, CompletionError, CutReason, LiveBlock, LiveResponse, Outcome,
    ResponseEvent, Step, Usage, UsageError, UsageTotals,
};
