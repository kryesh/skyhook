//! Where a call runs, and the paths its arguments and results name on the targets.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook_config::target::{TargetName, TargetRef};
use skyhook_worker::op::TargetPath;

/// Canonical execution target and workspace.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
pub struct ExecutionLocation {
    pub target: TargetRef,
    pub workspace: TargetPath,
}

impl ExecutionLocation {
    #[must_use]
    pub fn root(workspace: TargetPath) -> Self {
        Self {
            target: TargetRef::Root,
            workspace,
        }
    }

    #[must_use]
    pub fn named(target: TargetName, workspace: TargetPath) -> Self {
        Self {
            target: TargetRef::Named(target),
            workspace,
        }
    }

    pub fn is_root(&self) -> bool {
        self.target == TargetRef::Root
    }
}

// A path on an execution target, as tool arguments and results name one. An
// omitted target is the caller's own location; a named one resolves with the
// same rules as a tool's `target` argument. The `target` property is offered
// only with target selection, so schemas add it where that capability applies.
#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TargetPath")]
pub struct TargetedPath {
    pub path: TargetPath,
    #[serde(default)]
    #[schemars(skip)]
    pub target: Option<TargetRef>,
}

impl TargetedPath {
    /// Where schemas define this type.
    pub const SCHEMA: &'static str = "/$defs/TargetPath";

    /// The `target` property schemas add where the caller can select targets.
    /// It names the host holding a path, which need not be where the operation
    /// runs, so its wording differs from [`TargetRef::schema`]. Arguments also
    /// accept null for an omitted target; results omit it.
    pub fn target_schema(contract: &schemars::generate::Contract) -> serde_json::Value {
        let types = if contract.is_deserialize() {
            serde_json::json!(["string", "null"])
        } else {
            serde_json::json!("string")
        };
        serde_json::json!({
            "type": types,
            "description": "Target holding the path; omitted means your own"
        })
    }
}
