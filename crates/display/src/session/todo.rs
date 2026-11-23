//! An item of an agent's advisory checklist.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use skyhook_base::{enums::NamedEnum, newtype::Prose};

#[derive(Clone, Copy, Debug, Serialize, JsonSchema, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TodoItem {
    /// Instruction or step to carry out
    pub text: Prose,
    pub status: TodoStatus,
}
