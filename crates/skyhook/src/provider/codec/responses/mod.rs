//! Native Responses wire codec, shared by every Responses dialect.
use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::provider::codec::common::{Finish, Native, replay};
use crate::provider::codec::errors::ErrorSignals;
use skyhook_display::provider::CodecName;
use skyhook_display::provider::{
    ProviderError,
    protocol::{
        AssistantItem, Binding, BlockId, BlockRef, ItemId, ItemKind, ReplayFormat, ResponseEvent,
        Scope, TextBlock, ToolCall,
    },
};

mod decoder;
mod dialect;
mod encoder;
mod events;
mod input;
mod native;
mod reasoning;
mod terminal;

pub(crate) use decoder::Decoder;
pub use dialect::{CyberAccessProgram, ReasoningSummary};
pub(crate) use dialect::{Dialect, Instructions};

pub(crate) use encoder::{BODY_FIELDS, encode};
use native::{arguments, array, final_parts};
pub(crate) use reasoning::is_sealed;
use reasoning::{
    in_content, readable_reasoning, reasoning_parts, reasoning_position, reasoning_text,
};

const NATIVE: Native = Native(CodecName::Responses);

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    pub(super) use crate::provider::codec::common::tests::{
        Reduced, reasoning_item, reduce, scope,
    };
    pub(super) use skyhook_display::provider::protocol::{CutReason, Outcome};

    pub(super) fn completed(output: Vec<Value>) -> Value {
        json!({"type":"response.completed", "response":{"status":"completed", "output":output,
            "usage":{"input_tokens":20, "output_tokens":7, "input_tokens_details":{"cached_tokens":12}}}})
    }

    pub(super) fn done(index: usize, item: Value) -> Value {
        json!({"type":"response.output_item.done", "output_index":index, "item":item})
    }

    pub(super) fn added(index: usize, item: Value) -> Value {
        json!({"type":"response.output_item.added", "output_index":index, "item":item})
    }

    pub(super) fn function(id: &str, call_id: &str, arguments: &str) -> Value {
        json!({"type":"function_call", "id":id, "call_id":call_id,
            "name":"lookup", "arguments":arguments, "status":"completed"})
    }

    pub(super) fn call_item() -> Value {
        json!({"type":"function_call", "id":"fc_1", "call_id":"call_1", "name":"search",
            "arguments":"{\"query\":\"rust\"}", "status":"completed"})
    }

    pub(super) fn reasoning(id: &str, text: &str) -> Value {
        json!({"type":"reasoning", "id":id,
            "summary":[{"type":"summary_text", "text":text}]})
    }

    pub(super) fn message(id: &str, text: &str) -> Value {
        json!({"type":"message", "id":id, "role":"assistant", "status":"completed",
            "content":[{"type":"output_text", "text":text, "annotations":[]}]})
    }

    pub(super) fn decoder() -> Decoder {
        decoder_for("test-model")
    }

    pub(super) fn decoder_for(model: &str) -> Decoder {
        let dialect = Dialect::stateless();
        Decoder::new(model.into(), scope(), &dialect, ErrorSignals::NONE)
    }

    /// Feed every event, then reduce as the runtime would.
    pub(super) fn assemble(events: Vec<Value>) -> Result<Reduced, ProviderError> {
        assemble_with(decoder(), events)
    }

    pub(super) fn assemble_with(
        mut decoder: Decoder,
        frames: Vec<Value>,
    ) -> Result<Reduced, ProviderError> {
        let mut events = Vec::new();
        for frame in frames {
            events.extend(decoder.feed(frame)?);
        }
        events.extend(decoder.finish()?);
        Ok(reduce(events))
    }

    pub(super) fn delta(item_id: &str, text: &str) -> Value {
        json!({"type":"response.output_text.delta", "item_id":item_id, "delta":text})
    }

    pub(super) fn unindexed_added(item: Value) -> Value {
        json!({"type":"response.output_item.added", "item":item})
    }

    pub(super) fn unindexed_done(item: Value) -> Value {
        json!({"type":"response.output_item.done", "item":item})
    }
}
