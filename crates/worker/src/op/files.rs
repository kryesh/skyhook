//! Reading, writing, editing and removing a target's files.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use skyhook_base::bounded::{Bounded, OutOfRange};
use skyhook_base::files::{Beginning, Entry, Expected, ReadFrom};
use skyhook_base::path::TargetPath;

use super::{Input, SpilledStream};
use crate::fs::PermissionPolicy;

/// Read a resolved path, naming it relative to `workspace`.
#[derive(Debug, Deserialize, Serialize)]
pub struct Read {
    pub path: TargetPath,
    pub workspace: TargetPath,
    pub mode: ReadMode,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum ReadMode {
    /// A directory listing, a file's bytes, or just the first bytes of a text
    /// file past `inline`, kept whole as `spill` on this machine.
    Capture {
        inline: u64,
        spill: crate::fs::spill::SpillName,
    },
    Directory,
    /// A regular file's bytes.
    File(ReadRange),
}

/// A file's bytes from `from` up to (but not including) `end`, or to EOF.
/// An opening event always reports the length of the file, not this range.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct ReadRange {
    pub from: ReadFrom,
    pub end: Option<u64>,
    pub page: Option<ReadPage>,
}

/// Stop after `bytes` from the starting position or `lines` LF terminators
/// and one following byte, whichever comes first. The extra byte distinguishes
/// the last page from one that continues.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct ReadPage {
    pub bytes: u64,
    pub lines: u64,
}

/// What a read sends as it runs, in order.
#[derive(Debug, Deserialize, Serialize)]
pub enum ReadEvent {
    /// The file opened, `length` bytes long; its bytes from `offset` follow.
    Opened { length: u64, offset: u64 },
    /// A file's next bytes.
    Bytes(#[serde(with = "serde_bytes")] Vec<u8>),
    /// A directory's next entries.
    Entries(Vec<Entry>),
}

#[derive(Debug, Deserialize, Serialize)]
pub enum ReadEnd {
    /// The directory's entries were all sent.
    Directory,
    /// The requested bytes were sent; `shown` names it relative to the workspace.
    File { shown: String },
    /// The text file was captured on this target; only its first bytes were sent.
    Spilled(SpilledStream),
    /// A file too long to send was neither text nor an image.
    Binary,
}

/// The directories in the resolved directory `dir` whose names `beginning` matches, as
/// [`DirectoryNames`](skyhook_base::files::DirectoryNames) answers them: a link to a
/// directory, wherever it leads, is one.
#[derive(Debug, Deserialize, Serialize)]
pub struct Subdirectories {
    pub dir: TargetPath,
    pub beginning: Beginning,
}

/// Create or replace a file atomically, creating the missing parents its expectation
/// allows.
#[derive(Debug, Deserialize, Serialize)]
pub struct Write {
    pub path: TargetPath,
    pub content: Content,
    /// The file's permission bits, whatever the umask and whatever the destination had;
    /// none for ordinary creation, keeping an existing file's permissions.
    pub mode: Option<Mode>,
    /// What the path must hold for the write to replace it, as [`Expected`] judges it;
    /// none replaces whatever is there.
    pub expected: Option<Expected>,
}

/// A file's nine Unix permission bits, `0o000` through `0o777`: never set-user-id,
/// set-group-id, sticky or file-type bits. A Windows file has no such bits, and there a
/// mode has no effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Mode(Bounded<0, 0o777>);

impl Mode {
    pub fn bits(self) -> u32 {
        u64::from(self.0) as u32
    }

    /// The permission bits of the file `metadata` describes.
    pub fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        let bits = Some(std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o777);
        #[cfg(not(unix))]
        let bits = {
            let _ = metadata;
            None::<u32>
        };
        bits.map(|bits| Self::try_from(bits).expect("masked to the permission bits"))
    }
}

impl TryFrom<u32> for Mode {
    type Error = OutOfRange;

    fn try_from(bits: u32) -> Result<Self, OutOfRange> {
        Bounded::try_from(u64::from(bits)).map(Self)
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub enum Content {
    Inline(#[serde(with = "serde_bytes")] Vec<u8>),
    /// Streamed by the host as the write runs.
    Streamed(#[serde(with = "super::input")] Input),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Written {
    pub bytes: u64,
}

/// The most match lines a mismatch shows; one more is listed when there are more.
pub const SHOWN_LINES: usize = 10;

// Replace exact text in a UTF-8 file and commit changes atomically. The replace tool's
// input: a doc comment would describe its schema.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Replace {
    pub path: TargetPath,
    #[schemars(length(min = 1))]
    pub old: String,
    pub new: String,
    /// Required number of matches. The edit fails if the actual count differs
    #[serde(default = "one")]
    pub count: usize,
}

const fn one() -> usize {
    1
}

// Remove a file, link or directory, a tree only when `recursive`. The remove tool's
// input: a doc comment would describe its schema.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Remove {
    pub path: TargetPath,
    /// Required for non-empty directory trees
    #[serde(default)]
    pub recursive: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RemoveKind {
    File,
    Directory,
    Symlink,
}

/// Create a directory where there is no entry yet.
#[derive(Debug, Deserialize, Serialize)]
pub struct CreateDir {
    pub path: TargetPath,
}

/// Move an entry to an unoccupied name without following a final link.
#[derive(Debug, Deserialize, Serialize)]
pub struct Rename {
    pub path: TargetPath,
    pub to: TargetPath,
}

/// Create a directory and its missing parents.
#[derive(Debug, Deserialize, Serialize)]
pub struct CreateDirs {
    pub path: TargetPath,
    /// Who may use the directory: one for files its user's alone is made as a spill's
    /// directory is, and one already there is used only as its user's own private one.
    pub mode: PermissionPolicy,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mode_holds_only_the_nine_permission_bits_when_made_and_when_received() {
        let sent = rmp_serde::to_vec(&0o755u32).unwrap();
        assert_eq!(rmp_serde::from_slice::<Mode>(&sent).unwrap().bits(), 0o755);
        assert_eq!(Mode::try_from(0o777).map(Mode::bits), Ok(0o777));
        for bits in [0o1000, 0o4755, 0o2755, 0o1777, 0o100644] {
            assert!(Mode::try_from(bits).is_err(), "{bits:o}");
            let sent = rmp_serde::to_vec(&bits).unwrap();
            assert!(rmp_serde::from_slice::<Mode>(&sent).is_err(), "{bits:o}");
        }
    }
}
