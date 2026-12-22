//! What a viewer reads of the files on its session's root, as the root's user: any it can
//! reach, a path that is not absolute resolving in the session's workspace.
use crate::identity::AgentId;
use crate::session::{ChangeAuthor, FileChange, Page, RecordSeq};
use serde::{Deserialize, Serialize};
use skyhook_base::workspace::{Details, Diffed, FileDiff, MAX_LINES, Refusal};
use skyhook_base::{bounded::Bounded, files::ReadFrom, path::TargetPath};
use skyhook_config::target::TargetRef;
use std::collections::{BTreeMap, HashSet};

/// The directory `dir`, each entry marked with how it differs from the `HEAD` of the
/// directory's repository, as [`skyhook_base::workspace::Listing`] names it, and whether Git ignores it.
#[derive(Serialize, Deserialize)]
pub struct Tree {
    pub dir: TargetPath,
}

/// At most `limit` bytes of the regular file `path`, from `from` on. A file of at most
/// [`READ_BYTES`] is read whole by one; a longer one by pages, each read from where the
/// one before it ended ([`FileRead::next`]), until one reaches the file's end. A page that
/// stops short of the end ends just after its last line end, or, where it holds none,
/// before the character its limit would split, so each page decodes alone.
#[derive(Serialize, Deserialize)]
pub struct ReadFile {
    pub path: TargetPath,
    pub from: ReadFrom,
    pub limit: Bounded<0, READ_BYTES>,
}

/// The most bytes one [`ReadFile`] answers, and so the most of a file a front end reads
/// whole: a longer file is read by pages of at most this many.
pub const READ_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRead {
    pub bytes: serde_bytes::ByteBuf,
    /// Where in the file `bytes` begin.
    pub offset: u64,
    pub end: PageEnd,
}

/// Where a page ends: where its read found the file's end, never at what the file stated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PageEnd {
    /// The file ends with the page.
    File,
    /// More of the file follows. It stated `length` bytes as it opened, which a file made
    /// as it is read, as a kernel's are, states wrongly.
    More { length: u64 },
}

impl FileRead {
    /// Where the page after this one begins: none once this one reached the file's end.
    pub fn next(&self) -> Option<ReadFrom> {
        let end = self.offset + self.bytes.len() as u64;
        match self.end {
            PageEnd::File => None,
            PageEnd::More { .. } => Some(ReadFrom::Byte(end)),
        }
    }

    /// Put this page into `held`, the bytes read of the file before it, where the page
    /// begins, never after what is held: a file cut shorter since the page before is held
    /// as long as it now is. Answers where the page after it begins.
    pub fn onto(self, held: &mut Vec<u8>) -> Option<ReadFrom> {
        let next = self.next();
        if self.offset == 0 {
            *held = self.bytes.into_vec();
        } else {
            held.truncate(usize::try_from(self.offset).unwrap_or(usize::MAX));
            held.extend_from_slice(&self.bytes);
        }
        next
    }
}

/// The files below the directory `dir` whose paths match the glob `pattern`, as
/// `.gitignore` patterns match.
#[derive(Serialize, Deserialize)]
pub struct Find {
    pub dir: TargetPath,
    pub pattern: String,
}

/// How the workspace differs from `HEAD` under `base`, file by file, with at most
/// [`LINES`](skyhook_base::workspace::LINES) lines of hunks shown across all of them, and of each file
/// in `extra` as many more as it names.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Diff {
    pub base: Base,
    pub extra: BTreeMap<TargetPath, Bounded<0, MAX_LINES>>,
}

/// What a diff compares with `HEAD`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Base {
    /// The whole workspace: everything uncommitted.
    Head(Details),
    /// The files the session's journal records changed on its root, by its jobs, its
    /// host or its viewers, and those below a directory it records removed.
    Session,
}

/// The changes the session's journal records to files, a page of them by when each was
/// journaled, which its root need not answer.
#[derive(Serialize, Deserialize)]
pub struct Edits {
    pub page: Page<RecordSeq>,
    pub limit: usize,
}

/// One journaled change of files: when, among whose records, by whom, on which target,
/// and what it changed there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    pub at: RecordSeq,
    pub timestamp_millis: i64,
    pub agent: AgentId,
    pub by: ChangeAuthor,
    pub target: TargetRef,
    pub changes: Vec<FileChange>,
}

/// What changed of the differences a
/// [subscription](crate::wire::ViewerSubscription::Files) holds, pushed as a change of files may have changed them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FilesPush {
    /// The whole answer after a change of kind, a read left unanswered or a subscriber
    /// falling behind what was pushed.
    Afresh(Result<Diffed, Refusal>),
    /// What changed of the files it holds: each whose difference is new or other, and
    /// each no longer changed.
    Changed {
        files: Vec<FileDiff>,
        gone: Vec<TargetPath>,
        more: bool,
    },
    /// The root could not be read for this change: what is held stands until a later
    /// change of files reads it again.
    Unanswered(crate::Refusal),
}

/// The differences a subscriber holds, as the pushes of its subscription leave them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Differences(Result<Diffed, Refusal>);

impl Differences {
    pub fn of(mut answer: Result<Diffed, Refusal>) -> Self {
        if let Ok(Diffed::Files { files, .. }) = &mut answer {
            order(files);
        }
        Self(answer)
    }

    pub fn answer(&self) -> &Result<Diffed, Refusal> {
        &self.0
    }

    pub fn files(&self) -> Option<&[FileDiff]> {
        match &self.0 {
            Ok(Diffed::Files { files, .. }) => Some(files),
            _ => None,
        }
    }

    pub fn file(&self, path: &str) -> Option<&FileDiff> {
        let files = self.files()?;
        let at = files
            .binary_search_by(|file| file.path.as_str().cmp(path))
            .ok()?;
        Some(&files[at])
    }

    /// The first answer after an unanswered read must be pushed even if identical.
    pub fn since(&self, before: Option<&Self>) -> Option<FilesPush> {
        let (Some(held), Ok(Diffed::Files { files, more })) =
            (before.and_then(Self::files), &self.0)
        else {
            return (before != Some(self)).then(|| FilesPush::Afresh(self.0.clone()));
        };
        let mut changed = Vec::new();
        let mut gone = Vec::new();
        changes(held, files, |change| match change {
            Change::New(file) | Change::Other(_, file) => changed.push(file.clone()),
            Change::Gone(path) => gone.push(path.clone()),
        });
        let same = before.is_some_and(|held| held.more() == *more);
        (!same || !changed.is_empty() || !gone.is_empty()).then_some(FilesPush::Changed {
            files: changed,
            gone,
            more: *more,
        })
    }

    pub fn more(&self) -> bool {
        matches!(self.0, Ok(Diffed::Files { more: true, .. }))
    }

    /// Compare subscriptions, e.g. when switching between an inventory and full detail.
    /// When acquiring detail for a previously omitted file, an editor can
    /// keep a read that matches the new answer.
    pub fn changed_since(
        &self,
        before: &Self,
        keep: impl Fn(&FileDiff, &FileDiff) -> bool,
        mut moved: impl FnMut(&TargetPath, bool),
    ) {
        changes(
            before.files().unwrap_or_default(),
            self.files().unwrap_or_default(),
            |change| match change {
                Change::New(file) => moved(&file.path, true),
                Change::Other(old, file) if old.mark == file.mark && keep(old, file) => {}
                Change::Other(_, file) => moved(&file.path, false),
                Change::Gone(path) => moved(path, true),
            },
        );
    }

    /// Hold a push, telling `moved` each changed path and whether it came or went.
    /// Only a whole snapshot needs comparing against every file held.
    pub fn pushed(&mut self, push: FilesPush, mut moved: impl FnMut(&TargetPath, bool)) {
        match push {
            FilesPush::Afresh(answer) => {
                let next = Self::of(answer);
                next.changed_since(self, |_, _| false, moved);
                *self = next;
            }
            FilesPush::Changed { files, gone, more } => {
                for path in &gone {
                    moved(path, true);
                }
                for file in &files {
                    moved(&file.path, self.file(file.path.as_str()).is_none());
                }
                if let Ok(Diffed::Files {
                    files: held,
                    more: held_more,
                }) = &mut self.0
                {
                    let replaced: HashSet<_> =
                        files.iter().map(|file| &file.path).chain(&gone).collect();
                    held.retain(|file| !replaced.contains(&file.path));
                    held.extend(files);
                    order(held);
                    *held_more = more;
                }
            }
            FilesPush::Unanswered(_) => {}
        }
    }
}

/// The repository orders raw paths, but lookup and merging compare their displayed
/// strings, whose order can differ after replacing non-UTF-8 bytes.
fn order(files: &mut [FileDiff]) {
    files.sort_by(|a, b| a.path.cmp(&b.path));
}

enum Change<'a> {
    New(&'a FileDiff),
    Other(&'a FileDiff, &'a FileDiff),
    Gone(&'a TargetPath),
}

/// Both snapshots are in path order.
fn changes(held: &[FileDiff], files: &[FileDiff], mut each: impl FnMut(Change<'_>)) {
    let mut held = held.iter().peekable();
    for file in files {
        while let Some(old) = held.next_if(|old| old.path < file.path) {
            each(Change::Gone(&old.path));
        }
        match held.next_if(|old| old.path == file.path) {
            None => each(Change::New(file)),
            Some(old) if old != file => each(Change::Other(old, file)),
            Some(_) => {}
        }
    }
    for old in held {
        each(Change::Gone(&old.path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_base::workspace::{Difference, Mark};

    /// Pages are held where each begins: a file cut shorter between two pages answers an
    /// empty last page at its new length, and is held as long as that.
    #[test]
    fn pages_are_held_where_each_begins() {
        let page = |offset, bytes: &[u8], end| FileRead {
            bytes: serde_bytes::ByteBuf::from(bytes),
            offset,
            end,
        };
        let mut held = Vec::new();
        let more = PageEnd::More { length: 9 };
        assert_eq!(
            page(0, b"abc\n", more).onto(&mut held),
            Some(ReadFrom::Byte(4))
        );
        assert_eq!(
            page(4, b"de\n", more).onto(&mut held),
            Some(ReadFrom::Byte(7))
        );
        assert_eq!(page(2, b"", PageEnd::File).onto(&mut held), None);
        assert_eq!(held, b"ab");
    }

    /// Every transition of three paths (absent, modified, added), including changes of
    /// truncation alone and entering or leaving a repository. A delta and a full snapshot
    /// must leave the same answer and report exactly the same paths to refresh.
    #[test]
    fn a_push_carries_what_changed_and_holding_it_holds_the_answer() {
        // In repository byte order, 0x80 precedes é, but its replacement follows it.
        let paths = ["a", "\u{fffd}", "é"];
        let mut answers = vec![(Ok(Diffed::NotARepository), BTreeMap::new())];
        for mut state in 0..2 * 3usize.pow(paths.len() as u32) {
            let mut files = Vec::new();
            let mut marks = BTreeMap::new();
            for path in paths {
                let mark = [None, Some(Mark::Modified), Some(Mark::Added)][state % 3];
                state /= 3;
                if let Some(mark) = mark {
                    marks.insert(path, mark);
                    files.push(FileDiff {
                        path: TargetPath::new(path),
                        mark,
                        difference: Difference::Binary,
                        digest: None,
                    });
                }
            }
            let answer = Ok(Diffed::Files {
                files,
                more: state != 0,
            });
            answers.push((answer, marks));
        }
        for (raw, old) in &answers {
            let before = Differences::of(raw.clone());
            assert_eq!(
                before.since(None),
                Some(FilesPush::Afresh(before.answer().clone()))
            );
            for path in paths {
                assert_eq!(
                    before.file(path).map(|file| file.mark),
                    old.get(path).copied()
                );
            }
            for (raw, new) in &answers {
                let after = Differences::of(raw.clone());
                let delta = after.since(Some(&before));
                assert_eq!(delta.is_some(), before != after);
                let expected: BTreeMap<_, _> = paths
                    .into_iter()
                    .filter_map(|path| {
                        let (old, new) = (old.get(path), new.get(path));
                        (old != new)
                            .then_some((TargetPath::new(path), old.is_none() || new.is_none()))
                    })
                    .collect();
                for push in delta.into_iter().chain([FilesPush::Afresh(raw.clone())]) {
                    let mut held = before.clone();
                    let mut moved = BTreeMap::new();
                    held.pushed(push, |path, changed_set| {
                        assert!(moved.insert(path.clone(), changed_set).is_none());
                    });
                    assert_eq!(held, after);
                    assert_eq!(moved, expected);
                }
            }
        }
    }
}
