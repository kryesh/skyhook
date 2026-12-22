//! The JavaScript host's requests, responses and script outcomes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use skyhook_tools::output::{FieldPointer, FieldPresentation};
use thiserror::Error;

use crate::{MAX_SOURCE_BYTES, engine::MIB};

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostRequest {
    Call {
        name: String,
        arguments: Map<String, Value>,
    },
    Receive,
}

/// Declared presentations of a value's fields; the script's own are rooted at
/// `/result/value`.
pub type Presented = BTreeMap<FieldPointer, FieldPresentation>;

/// Members a value omits whose schemas declare the value each stands for.
pub type Absent = BTreeMap<FieldPointer, Value>;

/// Tool failures travel in `Ok.value` as public JobViews; only a receive, or a
/// request that does not parse, fails.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum HostResponse<V = Value> {
    Ok {
        value: V,
        presented: Presented,
        #[serde(default, skip_serializing_if = "Absent::is_empty")]
        absent: Absent,
    },
    Failed {
        error: String,
    },
}

/// The script's outcome: what it returned, null when it threw, and why it failed
/// if it did. A returned value that does not convert keeps what did.
#[derive(Debug, Deserialize, Serialize)]
pub struct Finished {
    #[serde(flatten)]
    pub returned: Returned,
    pub failure: Option<Failure>,
}

impl Finished {
    /// Decode the runtime's envelope at the consumer, at the same JSON depth
    /// whether or not it crossed a connection.
    pub fn decode(json: String) -> Result<Self, JsError> {
        serde_json::from_str(&json).map_err(|error| JsError::InvalidOutput(error.to_string()))
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Returned {
    pub value: Value,
    pub presented: Presented,
}

/// An error's text with its other properties as details, or another thrown
/// value's JSON.
#[derive(Debug, Deserialize, Serialize)]
pub struct Failure {
    pub message: String,
    pub details: Option<Map<String, Value>>,
}

#[derive(Debug, Deserialize, Error, Serialize)]
pub enum JsError {
    #[error("JavaScript source exceeds the {MAX_SOURCE_BYTES}-byte limit")]
    SourceTooLarge,
    #[error("{0}")]
    Syntax(String),
    #[error("JavaScript runtime initialization failed: {0}")]
    Initialization(String),
    #[error("JavaScript execution failed: {0}")]
    Execution(String),
    #[error("JavaScript execution was cancelled")]
    Cancelled,
    #[error("JavaScript heap limit ({} MiB) exceeded", .0 / MIB)]
    HeapLimit(usize),
    /// With what the script returned, when only its conversion failed.
    #[error("{}", failure.message)]
    Failure {
        failure: Failure,
        returned: Box<Returned>,
    },
    #[error("JavaScript returned invalid JSON: {0}")]
    InvalidOutput(String),
}
