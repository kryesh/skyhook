//! Copying a file or a directory tree: on one target, or from one to another, each
//! running one operation whose streams the host relays to the other.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook_base::path::TargetPath;

use super::Input;

/// Copy a file or a directory tree to the resolved `to`, which names the destination
/// itself: a file's path, or the directory that takes a directory's contents. Missing
/// directories are made, a file identical to its source is left as it is, any other is
/// replaced atomically with its source's permission bits, a link is made anew with its
/// text, and nothing is removed. No directory below `to` is reached through a link.
#[derive(Debug, Deserialize, Serialize)]
pub struct Copy {
    pub from: CopyFrom,
    pub to: TargetPath,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum CopyFrom {
    /// A resolved path on this machine: no byte of it leaves.
    Here(TargetPath),
    /// What an [`Offer`] on another machine emits. The copy's own events are that
    /// offer's input.
    Offered(#[serde(with = "super::input")] Input),
}

/// Offer the file or directory tree at the resolved `path` to a [`Copy`] on another
/// machine: its entries, never one reached through a link, then the bytes of each file
/// that copy does not already hold. What it emits is the copy's input.
#[derive(Debug, Deserialize, Serialize)]
pub struct Offer {
    pub path: TargetPath,
    /// What the copy emits.
    #[serde(with = "super::input")]
    pub answers: Input,
}

/// What a copy did.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Copied {
    /// The files written and links made.
    pub copied: u64,
    /// The files and links the destination already held as their source has them.
    pub unchanged: u64,
    /// The bytes of the files written.
    pub bytes: u64,
    pub skipped: Vec<Uncopied>,
}

// An entry a copy left out, by its path below the copy's source, `/` between its names.
// Part of the copy tool's result: a doc comment would describe its schema.
#[derive(Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
pub struct Uncopied {
    pub path: String,
    pub reason: UncopiedReason,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UncopiedReason {
    /// Neither a file, a directory nor a link
    SpecialFile,
    /// The destination could not create the link
    LinkNotCreated,
    /// A name that is not text, or that the destination cannot hold
    UnusableName,
}
