//! What a reader is told of a job's captures, and of the files holding its fields.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook_config::target::TargetRef;
use skyhook_tools::output::FieldPointer;

/// Descriptors describe raw captures, not a replacement structured result. In
/// particular, incomplete JSON is only safe to read through explicit byte paging
#[serde_with::skip_serializing_none]
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq)]
pub struct CaptureDescriptor {
    pub field: FieldPointer,
    pub complete: bool,
    /// The capture's page, when the host hydrated one
    pub output: Option<Box<crate::job::JobView>>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FilePlace {
    /// The session host, for what the session moved there.
    SessionHost,
    /// The job's target, for what it wrote or was asked to read.
    Target(TargetRef),
}

/// What a read of a job's output found past the part of a field the session holds: the
/// rest of it is in a file its job's target keeps, which the reader does not reach.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, thiserror::Error)]
#[error(
    "The rest of {field} ({bytes} bytes in all) is kept on `{target}`, which a viewer does not reach"
)]
pub struct Unheld {
    pub field: FieldPointer,
    /// The target the job ran on, which keeps the file.
    pub target: TargetRef,
    /// The bytes the file holds of the field.
    pub bytes: u64,
}

/// A file that holds a field's bytes in place of the session's database, as host
/// inspection shows it to the session's user.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FieldFile {
    pub field: FieldPointer,
    pub place: FilePlace,
    pub path: skyhook_base::path::TargetPath,
    /// The bytes the file held of the field when it was saved.
    pub bytes: u64,
    /// Why the session host can no longer read the file it kept.
    pub unreadable: Option<String>,
}
