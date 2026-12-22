//! What a root answers of its files: listings, diffs and searches, and why it refused
//! one. Both ends of a viewer's read hold these, so they build for a browser too.

use crate::{failure::Failure, files::Entry, path::TargetPath};
use serde::{Deserialize, Serialize};

/// Why a root refused to list, search or compare its files.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Refusal {
    Path(Failure),
    Repository(Unreadable),
}

impl From<Unreadable> for Refusal {
    fn from(unreadable: Unreadable) -> Self {
        Self::Repository(unreadable)
    }
}

/// Why the workspace's repository could not be read: where, and the reader's account
/// of why, for a person.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Unreadable {
    pub part: Part,
    pub reason: String,
}

impl Unreadable {
    pub fn at(part: Part) -> impl FnOnce(&dyn std::fmt::Display) -> Self {
        move |reason| Self {
            part,
            reason: reason.to_string(),
        }
    }
}

/// What of a repository a read failed on.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Part {
    /// Finding it from the workspace.
    Discovery,
    Configuration,
    /// `HEAD`, the reference it names, or the commit and trees they reach.
    Head,
    Index,
    /// An object a comparison or a diff read.
    Object,
}

/// How a path differs from `HEAD`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
pub enum Mark {
    /// `HEAD` holds other content there, or another kind of entry.
    Modified,
    /// Staged in the index, and not in `HEAD`.
    Added,
    /// In `HEAD`, and gone from the workspace.
    Deleted,
    /// Named by neither `HEAD` nor the index, and not ignored.
    Untracked,
}

impl Mark {
    /// A directory shows the change its entries share, or a modification for a mix.
    pub fn combine(self, other: Self) -> Self {
        if self == other { self } else { Self::Modified }
    }
}

/// Why one side of a change could not be read, so its content is not shown.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Unread {
    Workspace(Failure),
    Repository(Unreadable),
}

/// The most nodes one listing holds: a directory of more lists the first of them.
pub const NODES: usize = 10_000;

/// A directory's entries, as the directory's repository marks them: the nearest at or above
/// the directory that is within the workspace, else the workspace's.
#[derive(Debug, Deserialize, Serialize)]
pub struct Listing {
    /// Up to [`NODES`] of them, in the order the directory lists its entries, then what is
    /// gone from it.
    pub nodes: Vec<Node>,
    /// Whether the directory holds more nodes than are listed.
    pub more: bool,
    /// How many files under the directory, however deep, differ from the `HEAD` of its
    /// repository: none where it is in none, or its root reads none.
    pub changed: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Node {
    /// An entry the directory holds, marked by the directory's repository. A directory's
    /// mark is its own where that repository names it changed whole, as it does a
    /// repository nested there; otherwise the one the changes below it share, or
    /// `Modified` where they differ; none where nothing below it changed. It is `ignored`
    /// where Git ignores it: that repository's ignore rules exclude it, or a directory
    /// above it, and its index tracks nothing at or below it.
    Held {
        entry: Entry,
        mark: Option<Mark>,
        ignored: bool,
    },
    /// What `HEAD` holds in the directory and the workspace no longer does: a file, or a
    /// directory of them. A file that a directory replaced is one, beside the directory.
    Deleted { name: String, directory: bool },
}

/// The lines a diff shows across all its files, before any of them is asked for more.
pub const LINES: u64 = 2_000;

/// The most lines a diff may be asked to show of one file beyond its share of [`LINES`].
pub const MAX_LINES: u64 = 100_000;

/// The most bytes of one line a diff shows: a longer line, minified or generated, is cut
/// there and says so.
pub const LINE_BYTES: usize = 1024;

/// The most bytes of paths and lines one diff answers: a sixty-fourth of what a
/// connection holds of messages in flight (`skyhook_base::limits::Unfinished`), so the
/// answer never crowds out the other calls sharing the root's connection.
pub const ANSWER_BYTES: usize = 4 * 1024 * 1024;

/// The most files one diff lists.
pub const FILES: usize = 10_000;

/// Open files request a worktree digest as well as their hunks. An inventory
/// omits hunks for all other paths without changing which files or lines fit.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
pub struct Details {
    pub open: std::collections::BTreeSet<TargetPath>,
    pub inventory: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Diffed {
    /// The workspace is in no repository with a worktree, or its root reads none, so it
    /// has no `HEAD` to differ from.
    NotARepository,
    /// Each changed file, in path order, up to [`FILES`] of them and [`ANSWER_BYTES`]:
    /// `more` where more changed.
    Files { files: Vec<FileDiff>, more: bool },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct FileDiff {
    pub path: TargetPath,
    pub mark: Mark,
    pub difference: Difference,
    /// SHA-256 of an open file read directly from the worktree, not a link name or indexed blob.
    pub digest: Option<[u8; 32]>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Difference {
    /// The lines `HEAD` holds that the workspace does not, and the reverse, counted
    /// whole, with the hunks that hold them as far as the diff's lines and its bytes
    /// reach: `more` where some of this file's changed lines are not shown.
    Lines {
        added: u64,
        removed: u64,
        hunks: Vec<Hunk>,
        more: bool,
    },
    /// The sides differ in too much for their hunks to be worked out: how many lines each
    /// holds.
    Unmeasured {
        old: u64,
        new: u64,
    },
    /// Either side is not text.
    Binary,
    /// A submodule's commit changed, or a repository nested in the workspace is untracked:
    /// either is a repository of its own, whose lines are not shown.
    Submodule,
    Unread(Unread),
    /// Only the path and mark were requested for this file.
    Omitted,
}

/// One run of changes with the unchanged lines a diff shows either side of each, two changes
/// whose unchanged lines would meet or overlap in one run: where it is in each side, and its
/// lines in order, each change's removed lines before its added.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Hunk {
    pub old: Span,
    pub new: Span,
    pub lines: Vec<Line>,
}

/// A run of `len` lines of one side, after the first `start` of it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Span {
    pub start: u32,
    pub len: u32,
}

/// A line of a hunk, without its line end, shown lossily where it is not UTF-8, and `cut`
/// where its text stops before the line does.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Line {
    pub sign: Sign,
    pub text: String,
    pub end: LineEnd,
    pub cut: bool,
}

/// How the line ends, even when only part of its text is shown.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum LineEnd {
    Lf,
    Crlf,
    Missing,
}

/// Which side a line of a hunk is of.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Sign {
    Removed,
    Added,
    /// Both sides hold it.
    Unchanged,
}

/// The most paths one search answers.
pub const FOUND: usize = 10_000;

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Found {
    /// Up to [`FOUND`] of them, in no order: relative to the workspace where they are in
    /// it, else whole.
    pub paths: Vec<String>,
    /// Whether more match than are listed.
    pub more: bool,
}
