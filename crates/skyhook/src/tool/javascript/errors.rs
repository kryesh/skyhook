//! Conversion from engine and script failures to the tool result contract.

use serde_json::Value;

use crate::tool::ToolError;
use skyhook_base::failure::{Effects, Operation, Subject};
use skyhook_script::JsError;

pub(super) fn javascript_error(error: JsError) -> ToolError {
    let (operation, subject, effects) = match &error {
        JsError::SourceTooLarge | JsError::Syntax(_) => (
            Operation::Validate,
            "JavaScript source",
            Effects::NotStarted,
        ),
        JsError::Initialization(_) => (
            Operation::Prepare,
            "JavaScript runtime",
            Effects::NotStarted,
        ),
        JsError::Execution(_) | JsError::Cancelled | JsError::HeapLimit(_) => {
            (Operation::Execute, "JavaScript source", Effects::Unknown)
        }
        JsError::Failure { .. } => (Operation::Execute, "JavaScript source", Effects::Unknown),
        JsError::InvalidOutput(_) => (
            Operation::Deserialize,
            "JavaScript result",
            Effects::OutputIncomplete,
        ),
    };
    let error = match error {
        JsError::Cancelled => ToolError::cancelled(),
        JsError::Failure { failure, returned } => ToolError::with_output(
            failure.message,
            super::result::script_output(returned.value, failure.details)
                .with_presented(returned.presented.into_iter().collect()),
        ),
        error => ToolError::with_output(
            error.to_string(),
            super::result::script_output(Value::Null, None),
        ),
    };
    error
        .operation(operation, Subject::Label(subject.into()))
        .effects(effects)
}
