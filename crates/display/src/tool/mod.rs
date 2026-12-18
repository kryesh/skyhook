//! What a model is offered of a tool, what a front end shows of a call, and the
//! capabilities and permissions an agent's calls are admitted under.
pub mod hints;
pub mod policy;

/// Host tool names, shared by registration and host presentation.
pub mod names {
    pub const AGENT: &str = "agent";
    pub const SCRIPT: &str = "script";
}

/// The schema keyword marking a type the prompt spells out in full, holding the name a result
/// type gives it instead of expanding it. A mark, not a title, so that a host type sharing the
/// name keeps its fields.
pub const DOCUMENTED: &str = "x-skyhook-documented";

#[derive(
    Clone,
    Copy,
    Debug,
    serde::Serialize,
    schemars::JsonSchema,
    PartialEq,
    Eq,
    skyhook_base::enums::NamedEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum DenialCode {
    PermissionDenied,
}

/// A tool as a model is offered it.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}
