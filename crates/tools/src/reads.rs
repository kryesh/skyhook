//! Result contracts of reads that a connected root can run. A browser can read
//! their schemas without the tools or the worker that runs them.
use crate::schema::{Absence, ResultSchema};
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use skyhook_base::files::Skipped;
#[cfg(not(target_family = "wasm"))]
use skyhook_base::files::{Entry, EntryKind};
use std::sync::{Arc, LazyLock};

#[cfg(not(target_family = "wasm"))]
mod receipt;
#[cfg(not(target_family = "wasm"))]
pub use receipt::{Collected, Receipt, Snapshot, json_field};

/// A built-in the session can delegate to a script's root.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadTool {
    Read,
    Glob,
    Search,
}

impl ReadTool {
    pub fn result_schema(self) -> &'static Arc<Value> {
        self.declaration().normalized()
    }

    pub(crate) fn declaration(self) -> &'static ResultSchema {
        static READ: LazyLock<ResultSchema> = LazyLock::new(ResultSchema::of::<ReadOutput>);
        static GLOB: LazyLock<ResultSchema> = LazyLock::new(ResultSchema::of::<GlobOutput>);
        static SEARCH: LazyLock<ResultSchema> = LazyLock::new(ResultSchema::of::<SearchOutput>);
        match self {
            Self::Read => &READ,
            Self::Glob => &GLOB,
            Self::Search => &SEARCH,
        }
    }
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReadOutput<'a> {
    File { content: &'a str },
    Directory { entries: &'a DirectoryGroups },
    Image { image: ImageSummary },
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
pub struct DirectoryGroups {
    files: Vec<DirectoryFile>,
    directories: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(!default, transform = Absence::List)]
    symlinks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(!default, transform = Absence::List)]
    other: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
struct DirectoryFile {
    name: String,
    bytes: u64,
}

#[cfg(not(target_family = "wasm"))]
impl DirectoryGroups {
    /// Classifies by the entry's own metadata, so a symlink is never followed.
    pub(crate) fn push(&mut self, entry: Entry) {
        let Entry { name, kind } = entry;
        match kind {
            EntryKind::File { bytes } => self.files.push(DirectoryFile { name, bytes }),
            EntryKind::Directory => self.directories.push(name),
            EntryKind::Symlink => self.symlinks.push(name),
            EntryKind::Other => self.other.push(name),
        }
    }

    pub(crate) fn sort(&mut self) {
        self.files.sort_by(|left, right| left.name.cmp(&right.name));
        for names in [&mut self.directories, &mut self.symlinks, &mut self.other] {
            names.sort();
        }
    }
}

/// An attached image as a tool result describes it; the image itself is attached
#[derive(Serialize, JsonSchema)]
pub struct ImageSummary {
    format: skyhook_media::ImageFormat,
    bytes: u64,
}

impl From<&skyhook_media::ImageRef> for ImageSummary {
    fn from(image: &skyhook_media::ImageRef) -> Self {
        Self {
            format: image.format,
            bytes: image.blob.bytes,
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub struct SearchOutput<'a> {
    // A search yields files as they finish. Keep that order in the journal.
    #[schemars(with = "std::collections::BTreeMap<String, Vec<String>>")]
    pub matches: IndexMap<String, Vec<String>>,
    /// Files the search could not cover; when present, `matches` is incomplete
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    #[schemars(transform = Absence::List)]
    pub skipped: &'a [Skipped],
}

#[derive(Default, Serialize, JsonSchema)]
pub struct GlobOutput {
    pub paths: Vec<String>,
}

#[cfg(not(target_family = "wasm"))]
impl<'a> SearchOutput<'a> {
    pub(crate) fn captured(skipped: &'a [Skipped]) -> Self {
        Self {
            matches: IndexMap::new(),
            skipped,
        }
    }
}
