//! The execution facts a call carries beside its handler arguments: whether it
//! runs in the background, the name its job shows, and the target it selects.

use serde::{Deserialize, de::value::MapDeserializer};
use serde_json::Value;

use super::{Arguments, RegisteredTool, TargetInput, ToolPlacement, ToolSpec};
use skyhook_base::failure::{Operation, Subject};
use skyhook_config::target::TargetRef;
use skyhook_display::job::JobName;
use skyhook_tools::error::AdmissionError;

pub const BACKGROUND: &str = "bg";
pub(super) const NAME: &str = "name";
pub const TARGET: &str = "target";

pub(super) fn background_schema() -> Value {
    serde_json::json!({
        "type": "boolean",
        "default": false,
        "description": "Run in background"
    })
}

pub(super) fn name_schema() -> Value {
    serde_json::json!({
        "type": ["string", "null"],
        "pattern": skyhook_display::job::NAME_PATTERN,
        "description": "Lowercase kebab-case name shown in job state and notifications"
    })
}

/// How the call's job runs: in the background, under a display name.
pub struct JobLaunch {
    pub background: bool,
    pub name: Option<JobName>,
}

pub struct ExecutionEnvelope {
    pub launch: JobLaunch,
    pub target: Option<TargetRef>,
    /// Removed for the handler, restored in order for approval and the journal.
    pub(crate) fields: Vec<(usize, String, Value)>,
}

/// The envelope's parts a call names, as its schema admitted them.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Envelope {
    bg: bool,
    name: Option<JobName>,
    /// Parsed apart, so an invalid name refuses the reference it spells.
    target: Option<String>,
}

/// Take the envelope out of `arguments`, leaving the handler's own. Each part is
/// admitted only where the tool declares it.
pub fn split_envelope(
    spec: &ToolSpec,
    tool: &RegisteredTool,
    arguments: &mut Arguments,
) -> Result<ExecutionEnvelope, AdmissionError> {
    let mut fields = Vec::new();
    let mut take = |key: &str| {
        if let Some(index) = arguments.keys().position(|name| name == key) {
            let (name, value) = arguments
                .shift_remove_entry(key)
                .expect("key located above");
            fields.push((index, name, value));
        }
    };
    take(BACKGROUND);
    if tool.options.supports_name {
        take(NAME);
    }
    // Any other tool's `target`, if it declares one, is its own argument. One that a
    // path argument holds stays there for the handler.
    let held = match tool.placement() {
        ToolPlacement::Host => None,
        ToolPlacement::Workspace(TargetInput::Path(path)) => Some(path),
        ToolPlacement::Workspace(TargetInput::Execution | TargetInput::Destination) => {
            take(TARGET);
            None
        }
    };
    let entries = fields.iter().map(|(_, key, value)| (key.as_str(), value));
    let Envelope { bg, name, target } =
        Envelope::deserialize(MapDeserializer::<_, serde_json::Error>::new(entries))
            .map_err(AdmissionError::invalid_arguments)?;
    if bg && !spec.supports_background {
        return Err(AdmissionError::invalid_arguments(
            "background execution is unsupported",
        ));
    }
    let (target, named) = match held {
        None => (target.as_deref(), Subject::argument([TARGET])),
        Some(path) => (
            (arguments.get(path).and_then(|held| held.get(TARGET))).and_then(Value::as_str),
            Subject::argument([path, TARGET]),
        ),
    };
    let target = target.map(str::parse::<TargetRef>).transpose();
    let target = target.map_err(|error| {
        AdmissionError::from(crate::target::TargetError::from(
            skyhook_config::target::InvalidTarget::from(error),
        ))
        .operation(Operation::Validate, named)
    })?;
    let launch = JobLaunch {
        background: bg,
        name,
    };
    Ok(ExecutionEnvelope {
        launch,
        target,
        fields,
    })
}
