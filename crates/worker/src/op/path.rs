//! Path resolution: every path a call names, resolved where it runs before the
//! call is authorized. The host treats a target's paths as opaque text whose
//! components only the target supplies.
use serde::{Deserialize, Serialize};
use skyhook_base::path::TargetPath;

/// How a call uses a path, which decides how it resolves.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum PathKind {
    Existing,
    /// A file to write, whose missing parent directories the write creates.
    Writable,
    /// A file or a directory a copy writes, made with the directories missing above it
    /// as whichever its source is. One that is missing and spelled as a directory, with
    /// a trailing separator, resolves with one, so only a directory is put there.
    Destination,
    /// A new entry in an existing directory. Like a removal, never follow a final link.
    NewEntry,
    Removable,
    /// An existing directory a process runs in.
    WorkingDirectory,
    /// A directory a job runs in, which inside the authorization root need not
    /// exist yet: a write may create it.
    Workspace,
}

/// The workspace a call's `segments` name on the target, joined in order there, a
/// later absolute segment replacing those before it, as the target resolves it: `~`
/// names the home directory, where a login starts, and a relative one is in it.
#[derive(Debug, Deserialize, Serialize)]
pub struct Workspace {
    pub segments: Vec<TargetPath>,
}

/// Resolve `paths` in `workspace`, each as its kind is used.
#[derive(Debug, Deserialize, Serialize)]
pub struct Resolve {
    pub workspace: TargetPath,
    pub paths: Vec<(TargetPath, PathKind)>,
}
