//! Configuration for the JavaScript host's tool surface.

use serde::Serialize;

use crate::tool::catalog::{ScriptBinding, ToolSurface};
use skyhook_display::job::JobState;

#[derive(Serialize)]
pub(super) struct Config {
    pub(super) builders: Vec<String>,
    /// The states a job ends in, which a call's view unwraps to its result or error.
    pub(super) terminal: Vec<JobState>,
    /// The module name of the submitted body's frames.
    pub(super) filename: &'static str,
}

/// The `tool.<name>` calls a script on `surface` may make.
pub(super) fn script_calls(surface: &ToolSurface) -> Vec<String> {
    (surface.specs())
        .filter(|tool| tool.script_binding != ScriptBinding::Unavailable)
        .map(|tool| tool.name.clone())
        .collect()
}
