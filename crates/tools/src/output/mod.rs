//! A tool call's output: its value and the evidence its producer owns, the captures its
//! fields stream into, and how presentation shows its fields.

#[cfg(not(target_family = "wasm"))]
pub(crate) mod capture;
pub mod json;
mod pointer;
mod presentation;

use serde::Serialize;
use skyhook_base::enums::NamedEnum;

#[cfg(not(target_family = "wasm"))]
pub use capture::{
    Abandonment, CaptureEvent, CaptureFile, CaptureId, FinishedOutput, Output, OutputContext,
    OutputEvent, OutputSink, OutputWriter, ProducedOutput,
};
#[cfg(not(target_family = "wasm"))]
pub(crate) use capture::{AsyncOutput, PendingOutput};
pub use pointer::{FieldPointer, InvalidFieldPointer, TextCaptureField};
pub use presentation::{FieldPresentation, JsonText, PREVIEW, Presented, complete, ends};

#[derive(Clone, Copy, Debug, Serialize, schemars::JsonSchema, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum CaptureKind {
    Text,
    Json,
}

/// Whether a producer's streams ran to their end; a timeout cuts them short.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamEnd {
    #[default]
    Finished,
    Cut,
}
