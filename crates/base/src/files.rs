//! A target's files as both ends read them: a directory's entries, the names a directory
//! is completed from, where a read starts, what a write expects to replace, and the
//! directories a call created.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::failure::{Effects, Failure};

/// An image signature shared by targets that stream images rather than spilling
/// them as text, and the host that decodes them. A signature need not be binary.
pub enum ImageSignature {
    Png,
    Jpeg,
    Gif,
    WebP,
}

impl ImageSignature {
    /// The longest signature, a WebP's RIFF header.
    pub const BYTES: usize = 12;

    pub fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(b"\xff\xd8\xff") {
            Some(Self::Jpeg)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            Some(Self::WebP)
        } else {
            None
        }
    }
}

/// Where in a file a read starts, found on its target so nothing before it is sent.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum ReadFrom {
    #[default]
    Start,
    /// The start of this one-based line, or the file's end when it has fewer.
    Line(u64),
    /// This byte, or the file's end when it is shorter.
    Byte(u64),
}

/// A directory entry, classified by its own metadata: a link is never followed.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Entry {
    /// For display: a name that is not text is shown lossily.
    pub name: String,
    pub kind: EntryKind,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum EntryKind {
    File { bytes: u64 },
    Directory,
    Symlink,
    Other,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct Skipped {
    pub path: String,
    pub reason: SkipReason,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// A directory entry could not be listed
    Unlisted,
    /// The file could not be opened
    Unopened,
    /// Reading stopped partway, including at a line beyond the memory guard
    Unread,
    /// File excluded as binary
    Binary,
}

/// What the names a directory is completed from begin with.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Beginning(pub String);

impl Beginning {
    /// Whether `name` begins with this, a hidden one, beginning with `.`, only where this
    /// does too.
    pub fn matches(&self, name: &str) -> bool {
        name.starts_with(&self.0) && (self.hidden() || !name.starts_with('.'))
    }

    /// Whether this asks for hidden names.
    pub fn hidden(&self) -> bool {
        self.0.starts_with('.')
    }
}

/// The first names of a directory's directories that a [`Beginning`] matched, in name
/// order, at most [`MOST`](Self::MOST), and whether more may: every name that matched and
/// sorts before the last answered is answered.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryNames {
    pub names: Vec<String>,
    pub more: bool,
}

impl DirectoryNames {
    /// The most names one answer holds.
    pub const MOST: usize = 50;
}

/// What a write expects to replace, judged as it commits; a path that holds anything else
/// is refused and left as it was. Only writes through the same worker process are held
/// off between that judgement and the commit: under a digest, a writer outside it can
/// still change the file in between, and that change is replaced.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Expected {
    /// Nothing, not even a link.
    Absent,
    /// A regular file, named by the path itself rather than through a link, whose
    /// content has this SHA-256.
    Digest([u8; 32]),
}

impl Expected {
    /// Whether a write may create its path's missing parents: one that expects a file
    /// found them there.
    pub fn creates_parents(self) -> bool {
        self == Self::Absent
    }
}

/// Whether a call created directories to hold what it makes.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum Directories {
    #[default]
    Existed,
    Created,
}

impl Directories {
    /// What a failure with `effects` changed once these directories remain, when that is
    /// more: created ones are a partial change unless the destination was replaced anyway.
    pub fn left(self, effects: Option<Effects>) -> Option<Effects> {
        let replaced = effects == Some(Effects::DestinationReplaced);
        (self == Self::Created && !replaced).then_some(Effects::PartialChange)
    }
}

impl Failure {
    /// This failure as it leaves the directories `created` to hold what it makes.
    #[must_use]
    pub fn left_by(mut self, created: Directories) -> Self {
        self.effects = created.left(self.effects).or(self.effects);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A beginning matches the names it begins, and a hidden name only where it begins
    /// with `.` too: the empty one matches every name not hidden.
    #[test]
    fn a_beginning_matches_what_it_begins_and_hidden_names_only_when_hidden() {
        let names = ["src", "Src", "skyhook", ".config", ".cache", "s p a c e"];
        let matched = |beginning: &str| {
            let beginning = Beginning(beginning.to_owned());
            let names = names.iter().filter(|name| beginning.matches(name));
            names.copied().collect::<Vec<_>>()
        };
        assert_eq!(matched(""), ["src", "Src", "skyhook", "s p a c e"]);
        assert_eq!(matched("s"), ["src", "skyhook", "s p a c e"]);
        assert_eq!(matched("s "), ["s p a c e"]);
        assert_eq!(matched("."), [".config", ".cache"]);
        assert_eq!(matched(".ca"), [".cache"]);
    }
}
